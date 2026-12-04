use super::{Emulator, Output, Session, status};
use crate::session::metadata::{StartupShell, process_is_shell};
use crate::{lock, pty};
use fief_core::protocol::{ExitInfo, ProgramState, ProgramStatus, Resume};
use fief_external::{
    foreground::shell_job_group,
    shell_integration::{CommandReport, RunningCommand},
    terminal::{PROGRAM_STATUS_QUERY_REPLY, Sequence},
};
use std::{
    cell::LazyCell,
    mem,
    os::fd::OwnedFd,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

const COMMAND_RESULT_THRESHOLD: Duration = Duration::from_secs(10);
const COMMAND_TITLE_LIMIT: usize = 80;

pub(super) struct StartedCommand {
    command: RunningCommand,
    accepted_at: Instant,
}

impl StartedCommand {
    fn result(self, exit_status: i32, ended_at: Instant) -> Option<ProgramStatus> {
        let duration = ended_at.duration_since(self.accepted_at);
        if duration < COMMAND_RESULT_THRESHOLD {
            return None;
        }
        let title = match self.command {
            RunningCommand::Recorded(resume) => resume
                .line
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(|line| match line.char_indices().nth(COMMAND_TITLE_LIMIT) {
                    Some(_) => {
                        let mut title: String =
                            line.chars().take(COMMAND_TITLE_LIMIT - 1).collect();
                        title.push('…');
                        title
                    }
                    None => line.to_owned(),
                }),
            RunningCommand::Unrecorded { .. } | RunningCommand::HistoryExcluded => None,
        };
        let seconds = duration.as_secs();
        let duration = match seconds {
            0..60 => format!("{seconds}s"),
            60..3600 => format!("{}m {}s", seconds / 60, seconds % 60),
            _ => format!("{}h {:02}m", seconds / 3600, seconds / 60 % 60),
        };
        let (state, message) = if exit_status == 0 {
            (ProgramState::Done, duration)
        } else {
            (
                ProgramState::Error,
                format!("exit {exit_status} · {duration}"),
            )
        };
        Some(ProgramStatus {
            state,
            kind: None,
            app: None,
            title,
            message: Some(message),
            progress: None,
            seen: false,
        })
    }
}

impl Emulator {
    /// Feeds `bytes` up to each status sequence, answering queued requests before handling the
    /// sequence, so replies reach the PTY in stream order.
    pub(in crate::session) fn process(
        &mut self,
        bytes: &[u8],
        foreground_group: impl FnOnce() -> Option<i32>,
        out: &mut Output,
        mut on_command_report: impl FnMut(&mut CommandReport),
    ) {
        let foreground = LazyCell::new(foreground_group);
        let mut found = mem::take(&mut self.sequences);
        let mut sync_ends = mem::take(&mut self.sync_ends);
        self.scanner.scan(bytes, &mut found, &mut sync_ends);
        let mut candidates = sync_ends.as_slice();
        let mut start = 0;
        for (end, sequence) in found.drain(..) {
            self.advance_terminal(bytes, start, end, &mut candidates);
            self.flush(out);
            match sequence {
                Sequence::ProgramStatus(body) if body == b"?" => {
                    out.pty.extend_from_slice(PROGRAM_STATUS_QUERY_REPLY)
                }
                Sequence::ProgramStatus(body) => {
                    if let Some(report) = status::parse_report(&body) {
                        let group = report
                            .needs_foreground_group()
                            .then(|| *foreground)
                            .flatten();
                        out.info_changed |= self.statuses.apply(report, group);
                    }
                }
                Sequence::CommandReport(command) => {
                    if let Some(mut report) = self
                        .shell_report_key
                        .as_deref()
                        .and_then(|nonce| command.decode(nonce))
                    {
                        if matches!(self.startup_shell, Some(StartupShell::Waiting(_))) {
                            self.startup_shell = None;
                        }
                        let cwd = match &report {
                            CommandReport::WorkingDirectory(cwd)
                            | CommandReport::HistoryExcluded(cwd)
                            | CommandReport::RestoredDuplicate(cwd) => Some(cwd),
                            CommandReport::Start(
                                RunningCommand::Recorded(Resume { cwd, .. })
                                | RunningCommand::Unrecorded { cwd },
                            ) => Some(cwd),
                            _ => None,
                        };
                        if let Some(cwd) = cwd {
                            self.set_link_cwd(Some(cwd.clone()));
                        }
                        on_command_report(&mut report);
                        out.clear_command_metadata |=
                            matches!(report, CommandReport::HistoryExcluded(_));
                        out.info_changed |= self.apply_command_report(report, Instant::now());
                    }
                }
                Sequence::WorkingDirectory(cwd) => {
                    self.set_link_cwd(cwd);
                }
                Sequence::PromptStart => {
                    if self.statuses.has_active() {
                        self.statuses.drop_active();
                        out.info_changed = true;
                    }
                }
                Sequence::Reset => {
                    self.statuses.clear();
                    out.info_changed = true;
                }
                Sequence::Notification(notification) => {
                    out.info_changed |= self.statuses.record_notification(notification);
                }
            }
            start = end;
        }
        self.advance_terminal(bytes, start, bytes.len(), &mut candidates);
        self.sequences = found;
        sync_ends.clear();
        self.sync_ends = sync_ends;
        self.flush(out);
    }

    fn apply_command_report(&mut self, report: CommandReport, accepted_at: Instant) -> bool {
        match report {
            CommandReport::Start(command) => self.start_reported_command(command, accepted_at),
            CommandReport::HistoryExcluded(_) => {
                self.start_reported_command(RunningCommand::HistoryExcluded, accepted_at)
            }
            CommandReport::End(exit_status) => {
                self.shell_reference_at = Some(SystemTime::now());
                if let Some((command, exit_status)) = self.running_command.take().zip(exit_status)
                    && let Some(result) = command.result(exit_status, accepted_at)
                {
                    self.statuses.command_result = Some(result);
                    true
                } else {
                    false
                }
            }
            CommandReport::JobStarted(pid) => {
                if self.running_history_excluded_command() {
                    self.history_excluded_groups.insert(shell_job_group(pid));
                }
                false
            }
            CommandReport::WorkingDirectory(_) | CommandReport::RestoredDuplicate(_) => false,
        }
    }

    fn start_reported_command(
        &mut self,
        mut command: RunningCommand,
        accepted_at: Instant,
    ) -> bool {
        self.shell_reference_at.get_or_insert_with(SystemTime::now);
        if let Some((line, name)) = self.restored_line_and_name.take()
            && let RunningCommand::Recorded(resume) = &mut command
            && resume.line == line
        {
            resume.program_name = Some(name);
        }
        self.running_command = Some(StartedCommand {
            command,
            accepted_at,
        });
        self.statuses.command_result.take().is_some()
    }

    pub(in crate::session) fn probe_foreground_command(
        &mut self,
        group: Option<i32>,
        shell_pid: i32,
    ) -> Option<&RunningCommand> {
        self.history_excluded_groups
            .retain(|&group| group != shell_pid && pty::process_exists(-group));
        if let Some(group) = group.filter(|&group| group != shell_pid)
            && self.running_history_excluded_command()
        {
            self.history_excluded_groups.insert(group);
        }
        self.reported_foreground_command(group, shell_pid)
    }

    pub(in crate::session) fn reported_foreground_command(
        &self,
        group: Option<i32>,
        shell_pid: i32,
    ) -> Option<&RunningCommand> {
        if self.history_excluded_shell_exec
            || self.shell_exec_pending()
            || group.is_some_and(|group| {
                group != shell_pid && self.history_excluded_groups.contains(&group)
            })
        {
            Some(&RunningCommand::HistoryExcluded)
        } else {
            self.reported_command()
        }
    }

    fn running_history_excluded_command(&self) -> bool {
        self.running_command
            .as_ref()
            .is_some_and(|started| matches!(started.command, RunningCommand::HistoryExcluded))
    }

    pub(in crate::session) fn reported_command(&self) -> Option<&RunningCommand> {
        let started = self.running_command.as_ref()?;
        if self.has_shell_integration() {
            self.active_shell_reference_at()?;
        }
        Some(&started.command)
    }

    pub(in crate::session) fn expect_restored_name(&mut self, resume: &Resume) {
        self.restored_line_and_name = self
            .shell_report_key
            .as_ref()
            .and(resume.program_name.as_ref())
            .map(|name| (resume.line.clone(), name.clone()));
    }

    pub(in crate::session) fn set_shell_integration(&mut self, key: String, watch: Arc<OwnedFd>) {
        self.shell_report_key = Some(key);
        self.shell_exec_watch = Some(watch);
    }

    pub(in crate::session) fn has_shell_integration(&self) -> bool {
        self.shell_report_key.is_some()
    }

    pub(in crate::session) fn active_shell_reference_at(&self) -> Option<SystemTime> {
        let reference_at = self.shell_reference_at?;
        let watch = self.shell_exec_watch.as_deref()?;
        (!pty::read_pending(watch)).then_some(reference_at)
    }

    pub(in crate::session) fn shell_exec_pending(&self) -> bool {
        self.shell_exec_watch
            .as_deref()
            .is_some_and(pty::read_pending)
    }

    pub(in crate::session) fn startup_shell_replaced(&self, pid: i32) -> bool {
        match &self.startup_shell {
            Some(StartupShell::Replaced) => true,
            Some(StartupShell::Waiting(executable)) => {
                self.shell_exec_pending() && StartupShell::is_replaced(pid, executable)
            }
            None => false,
        }
    }

    pub(in crate::session) fn shell_replaced(&mut self, pid: i32) -> bool {
        self.set_link_cwd(None);
        self.history_excluded_shell_exec = self.running_history_excluded_command();
        let startup_replaced = self.startup_shell_replaced(pid);
        self.startup_shell = startup_replaced.then_some(StartupShell::Replaced);
        if startup_replaced
            || self.history_excluded_shell_exec
            || self.running_command.is_none()
            || process_is_shell(pid) == Some(true)
        {
            self.running_command = None;
        }
        self.shell_report_key = None;
        self.shell_exec_watch = None;
        self.shell_reference_at = None;
        self.restored_line_and_name = None;
        startup_replaced
    }
}

impl Session {
    pub(in crate::session) fn handle_shell_replacement(&self) -> bool {
        let (replaced, changed) = {
            let mut emulator = lock(&self.emulator);
            let replaced = emulator.shell_replaced(self.pid);
            (replaced, mem::take(&mut emulator.frame_changed))
        };
        if changed {
            self.mark_dirty();
        }
        replaced
    }

    pub(crate) fn mark_seen(&self) -> bool {
        let mut emulator = lock(&self.emulator);
        emulator.statuses.mark_seen();
        let status = emulator.statuses.aggregate();
        let mut info = lock(&self.info);
        let changed = info.status != status;
        if changed {
            info.status = status;
        }
        changed
    }

    pub(in crate::session) fn record_exit(&self, exit: ExitInfo) -> bool {
        let mut emulator = lock(&self.emulator);
        emulator.statuses.drop_active();
        let status = emulator.statuses.aggregate();
        let mut info = lock(&self.info);
        let mut changed = info.exit.as_ref() != Some(&exit) || info.status != status;
        info.exit = Some(exit);
        info.status = status;
        changed |= info.process.take().is_some();
        changed |= info.agent_program.take().is_some();
        changed |= info.agent.take().is_some();
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::tests::{emulator, process},
        *,
    };

    #[test]
    fn split_queries_keep_reply_order_and_only_released_output_changes_the_frame() {
        let mut terminal = emulator();
        let id = fief_core::protocol::SessionId("split-output".into());
        let mut sent = None;
        terminal.frames(&id, &mut sent);
        let out = process(&mut terminal, b"\x1b[5n\x1b]7501;?");
        assert_eq!(out.pty, b"\x1b[0n");
        assert!(!out.frame_changed);

        let out = process(&mut terminal, b"\x07\x1b[5n\x1b[?20");
        assert_eq!(out.pty, [PROGRAM_STATUS_QUERY_REPLY, b"\x1b[0n"].concat());
        assert!(!out.frame_changed);

        let out = process(&mut terminal, b"26hhidden\x1b[5n\x1b]7501;?\x07\x1b[?202");
        assert_eq!(out.pty, PROGRAM_STATUS_QUERY_REPLY);
        assert!(!out.frame_changed);
        assert!(terminal.frames(&id, &mut sent).is_empty());

        let out = process(&mut terminal, b"6l\x1b[5n");
        assert_eq!(out.pty, b"\x1b[0n\x1b[0n");
        assert!(out.frame_changed);
        assert_eq!(terminal.frames(&id, &mut sent)[0].lines[0].cells[0].ch, 'h');
    }

    #[test]
    fn repeated_title_and_status_preserve_metadata_and_status_recency() {
        let mut terminal = emulator();
        let title = b"\x1b]2;work\x07";
        let first = b"\x1b]7501;state=working:id=first:app=one\x07";
        let second = b"\x1b]7501;state=working:id=second:app=two\x07";
        assert!(process(&mut terminal, title).info_changed);
        assert!(!process(&mut terminal, title).info_changed);
        assert_eq!(terminal.title.as_deref(), Some("work"));
        assert!(process(&mut terminal, first).info_changed);
        assert!(!process(&mut terminal, first).info_changed);
        assert!(process(&mut terminal, second).info_changed);
        assert_eq!(
            terminal.statuses.aggregate().unwrap().app.as_deref(),
            Some("two")
        );
        assert!(process(&mut terminal, first).info_changed);
        assert_eq!(
            terminal.statuses.aggregate().unwrap().app.as_deref(),
            Some("one")
        );
    }

    #[test]
    fn status_samples_the_current_group_when_its_report_completes() {
        let mut terminal = emulator();
        let mut out = Output::default();
        for bytes in [
            b"\x1b[32mspinner".as_slice(),
            b"\x1b]7501;?\x07",
            b"\x1b]7501;state=working",
        ] {
            terminal.process(bytes, || panic!("no active report yet"), &mut out, |_| {});
        }
        assert!(terminal.statuses.aggregate().is_none());

        let mut lookups = 0;
        terminal.process(
            b"\x07\x1b]7501;state=blocked:id=second\x07",
            || {
                lookups += 1;
                Some(42)
            },
            &mut out,
            |_| {},
        );
        assert_eq!(lookups, 1);
        assert!(out.info_changed);
        assert_eq!(
            terminal.statuses.aggregate().unwrap().state,
            ProgramState::Blocked
        );
        assert!(!terminal.statuses.drop_active_of_ended(|group| group == 41));
        assert!(terminal.statuses.drop_active_of_ended(|group| group == 42));
        assert!(terminal.statuses.aggregate().is_none());

        terminal.process(
            b"\x1b]7501;state=done\x07",
            || panic!("finished status has no active group"),
            &mut out,
            |_| {},
        );
        assert_eq!(
            terminal.statuses.aggregate().unwrap().state,
            ProgramState::Done
        );
    }

    #[test]
    fn a_terminal_bell_creates_attention_only_when_none_exists() {
        let mut emulator = emulator();
        assert!(process(&mut emulator, b"\x07").info_changed);
        assert_eq!(
            emulator.statuses.aggregate(),
            Some(ProgramStatus {
                state: ProgramState::Attention,
                kind: None,
                app: None,
                title: None,
                message: None,
                progress: None,
                seen: false,
            })
        );
        assert!(!process(&mut emulator, b"\x07").info_changed);
        assert!(process(&mut emulator, b"\x1b]9;check this\x07").info_changed);
        assert!(!process(&mut emulator, b"\x07").info_changed);
        let status = emulator.statuses.aggregate().unwrap();
        assert_eq!(status.message.as_deref(), Some("check this"));
    }

    #[test]
    fn shell_directory_reports_cut_off_preceding_relative_output() {
        let mut terminal = emulator();
        terminal.shell_report_key = Some("test".into());
        let session = fief_core::protocol::SessionId("shell".into());
        process(
            &mut terminal,
            b"\x1b]7502;event=cwd:nonce=test:cwd=2f6f6c64\x07old.rs\r\n",
        );
        process(
            &mut terminal,
            b"\x1b]7502;event=cwd:nonce=other:cwd=2f66616b65\x07",
        );
        let frame = terminal.frames(&session, &mut None).remove(0);
        assert_eq!(frame.cwd.as_deref(), Some(std::path::Path::new("/old")));
        assert_eq!(frame.cwd_change_line, 0);
        process(
            &mut terminal,
            b"\x1b]7502;event=cwd:nonce=test:cwd=2f6e6577\x07new.rs\r\n",
        );
        let frame = terminal.frames(&session, &mut None).remove(0);
        assert_eq!(frame.cwd.as_deref(), Some(std::path::Path::new("/new")));
        assert_eq!(frame.cwd_change_line, 1);
    }

    #[test]
    fn shell_replacement_ends_the_reported_directory_after_buffered_output() {
        let mut terminal = emulator();
        let session = fief_core::protocol::SessionId("shell".into());
        let mut sent = None;
        process(
            &mut terminal,
            b"\x1b]7;file:///old\x07old.rs\r\n\x1b[?2026hbefore.rs\r\n",
        );
        let before = terminal.frames(&session, &mut sent).remove(0);
        assert_eq!(before.cwd.as_deref(), Some(std::path::Path::new("/old")));
        assert_eq!(before.cwd_change_line, 0);

        terminal.shell_replaced(std::process::id() as i32);
        process(&mut terminal, b"after.rs\x1b[?2026l");
        let after = terminal.frames(&session, &mut sent).remove(0);
        assert_eq!(after.cwd, None);
        assert_eq!(after.cwd_change_line, 2);
    }

    #[test]
    fn shell_replacement_keeps_the_command_when_the_executable_cannot_be_identified() {
        let mut terminal = emulator();
        terminal.shell_report_key = Some("test".into());
        process(
            &mut terminal,
            b"\x1b]7502;event=start:nonce=test:cwd=2f:cmd=736c656570203330:name=736c656570\x07",
        );

        terminal.shell_replaced(-1);

        assert!(matches!(
            terminal.reported_command(),
            Some(RunningCommand::Recorded(resume)) if resume.line == "sleep 30"
        ));
    }

    #[test]
    fn a_chunk_reports_bells_even_with_existing_attention() {
        let mut emulator = emulator();
        let out = process(&mut emulator, b"\x07");
        assert!(out.bell && out.info_changed);

        let out = process(&mut emulator, b"\x07\x1b]7501;?\x07\x07");
        assert!(out.bell);
        assert!(!out.info_changed);
        assert!(!process(&mut emulator, b"no bell").bell);
    }

    #[test]
    fn bell_terminators_do_not_create_attention() {
        let mut emulator = emulator();
        for bytes in [
            &b"\x1b]9;4;1;50\x07"[..],
            b"\x1b]777;notify;;\x07",
            b"\x1b]7501;?\x07",
            b"\x1b]90;message\x07",
        ] {
            assert!(!process(&mut emulator, bytes).info_changed);
            assert_eq!(emulator.statuses.aggregate(), None);
        }
    }

    #[test]
    fn bell_and_notifications_request_attention_while_working_and_are_ignored_while_blocked() {
        for (bytes, title, message) in [
            (&b"\x07"[..], None, None),
            (b"\x1b]9;123456\x07", None, Some("123456")),
            (
                b"\x1b]777;notify;title;body\x1b\\",
                Some("title"),
                Some("body"),
            ),
        ] {
            let mut emulator = emulator();
            process(&mut emulator, b"\x1b]7501;state=blocked\x07");
            assert!(!process(&mut emulator, bytes).info_changed);
            assert_eq!(
                emulator.statuses.aggregate().unwrap().state,
                ProgramState::Blocked
            );

            process(&mut emulator, b"\x1b]7501;state=working\x07");
            assert_eq!(
                emulator.statuses.aggregate().unwrap().state,
                ProgramState::Working
            );
            assert!(process(&mut emulator, bytes).info_changed);
            let status = emulator.statuses.aggregate().unwrap();
            assert_eq!(
                (
                    status.state,
                    status.title.as_deref(),
                    status.message.as_deref()
                ),
                (ProgramState::Attention, title, message)
            );
        }
    }

    #[test]
    fn reset_removes_attention_in_stream_order() {
        let mut emulator = emulator();
        process(&mut emulator, b"\x07\x1bc");
        assert_eq!(emulator.statuses.aggregate(), None);
        process(&mut emulator, b"\x1bc\x07");
        assert_eq!(
            emulator.statuses.aggregate().unwrap().state,
            ProgramState::Attention
        );
        process(&mut emulator, b"\x1b]777;notify;title;body\x07\x1bc");
        assert_eq!(emulator.statuses.aggregate(), None);
    }

    #[test]
    fn synchronized_bell_requests_attention_when_update_ends() {
        let mut emulator = emulator();
        assert!(!process(&mut emulator, b"\x1b[?2026h\x07").info_changed);
        assert_eq!(emulator.statuses.aggregate(), None);

        assert!(process(&mut emulator, b"\x1b[?2026l").info_changed);
        assert_eq!(
            emulator.statuses.aggregate().unwrap().state,
            ProgramState::Attention
        );
    }

    #[test]
    fn synchronized_bell_requests_attention_when_update_times_out() {
        let mut emulator = emulator();
        assert!(!process(&mut emulator, b"\x1b[?2026h\x07").info_changed);
        assert_eq!(emulator.statuses.aggregate(), None);

        let deadline = emulator
            .sync_deadline()
            .expect("synchronized update pending");
        let mut out = Output::default();
        emulator.stop_sync_if_due(&mut out, deadline);
        assert!(out.info_changed);
        assert_eq!(
            emulator.statuses.aggregate().unwrap().state,
            ProgramState::Attention
        );
    }

    #[test]
    fn terminal_output_cannot_replace_or_clear_an_authenticated_command() {
        let mut emulator = emulator();
        emulator.shell_report_key = Some("f87981ae7676488fbfd0b1682cdbb2edc".into());
        process(
            &mut emulator,
            b"\x1b]7502;event=start:nonce=f87981ae7676488fbfd0b1682cdbb2edc:cwd=2f:cmd=736c656570203330\x07",
        );
        let expected = Some(&RunningCommand::Recorded(Resume {
            line: "sleep 30".into(),
            submit: false,
            cwd: "/".into(),
            program_name: None,
        }));
        assert_eq!(
            emulator
                .running_command
                .as_ref()
                .map(|started| &started.command),
            expected
        );
        process(
            &mut emulator,
            b"\x1b]7502;event=start:nonce=other:cwd=2f:cmd=666f72676564\x07\x1b]7502;event=end:nonce=other\x07\x1b]133;A\x07\x1bc",
        );
        assert_eq!(
            emulator
                .running_command
                .as_ref()
                .map(|started| &started.command),
            expected
        );
        process(
            &mut emulator,
            b"\x1b]7502;event=end:nonce=f87981ae7676488fbfd0b1682cdbb2edc\x07",
        );
        assert!(emulator.running_command.is_none());
    }

    #[test]
    fn a_saved_program_name_applies_only_to_the_first_start_of_the_unchanged_line() {
        let mut emulator = emulator();
        emulator.shell_report_key = Some("test".into());
        let restore = Resume {
            line: "sleep 30".into(),
            submit: false,
            cwd: "/".into(),
            program_name: Some("wrapper".into()),
        };
        let unchanged =
            b"\x1b]7502;event=start:nonce=test:cwd=2f:cmd=736c656570203330:name=736c656570\x07";
        let edited =
            b"\x1b]7502;event=start:nonce=test:cwd=2f:cmd=736c656570203331:name=736c656570\x07";
        let end = b"\x1b]7502;event=end:nonce=test:status=0\x07";

        for (first, expected_name) in [(unchanged, "wrapper"), (edited, "sleep")] {
            emulator.expect_restored_name(&restore);
            for (report, name) in [(first, expected_name), (unchanged, "sleep")] {
                process(&mut emulator, report);
                let started = emulator.running_command.as_ref().unwrap();
                let RunningCommand::Recorded(resume) = &started.command else {
                    panic!("expected a recorded command");
                };
                assert_eq!(resume.program_name.as_deref(), Some(name));
                process(&mut emulator, end);
            }
        }
    }

    fn report_command_result(
        emulator: &mut Emulator,
        command: RunningCommand,
        elapsed: Duration,
        exit_status: Option<i32>,
    ) -> bool {
        let start = Instant::now();
        emulator.apply_command_report(CommandReport::Start(command), start);
        emulator.apply_command_report(CommandReport::End(exit_status), start + elapsed)
    }

    #[test]
    fn a_history_excluded_command_preserves_program_titles_and_status_text() {
        let mut emulator = emulator();
        emulator.shell_report_key = Some("test".into());
        let out = process(
            &mut emulator,
            b"\x1b]7502;event=excluded:nonce=test:cwd=2f\x07",
        );
        assert!(out.clear_command_metadata);
        process(
            &mut emulator,
            b"\x1b]0;program title\x07\x1b[22t\x1b]2;new title\x07\x1b[23t",
        );
        assert_eq!(emulator.title.as_deref(), Some("program title"));

        process(&mut emulator, b"\x1b]9;program message\x07");
        let status = emulator.statuses.aggregate().unwrap();
        assert_eq!(status.message.as_deref(), Some("program message"));
        process(&mut emulator, b"\x1b]777;notify;notice;details\x07");
        let status = emulator.statuses.aggregate().unwrap();
        assert_eq!(status.title.as_deref(), Some("notice"));
        assert_eq!(status.message.as_deref(), Some("details"));

        process(
            &mut emulator,
            b"\x1b]7501;state=done:app=app:title=dGl0bGU=:msg=bWVzc2FnZQ==\x07",
        );
        let status = emulator.statuses.aggregate().unwrap();
        assert_eq!(status.state, ProgramState::Done);
        assert_eq!(status.app.as_deref(), Some("app"));
        assert_eq!(status.title.as_deref(), Some("title"));
        assert_eq!(status.message.as_deref(), Some("message"));
    }

    #[test]
    fn an_excluded_start_updates_the_link_directory_in_output_order() {
        let mut terminal = emulator();
        terminal.shell_report_key = Some("test".into());
        let session = fief_core::protocol::SessionId("shell".into());
        process(
            &mut terminal,
            b"\x1b]7502;event=cwd:nonce=test:cwd=2f6f6c64\x07old.rs\r\n",
        );
        let out = process(
            &mut terminal,
            b"\x1b[?2026hbefore.rs\r\n\x1b]7502;event=excluded:nonce=test:cwd=2f6e6577\x07after.rs\r\n",
        );
        assert!(out.clear_command_metadata);
        let pending = terminal.frames(&session, &mut None).remove(0);
        assert_eq!(pending.cwd.as_deref(), Some(std::path::Path::new("/old")));

        process(&mut terminal, b"\x1b[?2026l");
        let frame = terminal.frames(&session, &mut None).remove(0);
        assert_eq!(frame.cwd.as_deref(), Some(std::path::Path::new("/new")));
        assert_eq!(frame.cwd_change_line, 2);
    }

    #[test]
    fn command_result_requires_ten_seconds_and_formats_the_first_non_blank_line() {
        let mut emulator = emulator();
        let command = || {
            RunningCommand::Recorded(Resume {
                line: format!("\n  \n  {}  \nsecond line", "가".repeat(81)),
                submit: false,
                cwd: "/".into(),
                program_name: None,
            })
        };
        assert!(!report_command_result(
            &mut emulator,
            command(),
            Duration::from_millis(9999),
            Some(0),
        ));
        assert_eq!(emulator.statuses.aggregate(), None);
        assert!(report_command_result(
            &mut emulator,
            command(),
            Duration::from_secs(10),
            Some(0),
        ));
        assert_eq!(
            emulator.statuses.aggregate(),
            Some(ProgramStatus {
                state: ProgramState::Done,
                kind: None,
                app: None,
                title: Some(format!("{}…", "가".repeat(79))),
                message: Some("10s".into()),
                progress: None,
                seen: false,
            })
        );
    }

    #[test]
    fn command_result_has_no_title_when_the_recorded_line_is_blank() {
        let mut emulator = emulator();
        let command = RunningCommand::Recorded(Resume {
            line: "\n  \n".into(),
            submit: false,
            cwd: "/".into(),
            program_name: None,
        });
        assert!(report_command_result(
            &mut emulator,
            command,
            Duration::from_secs(10),
            Some(0),
        ));
        assert_eq!(emulator.statuses.aggregate().unwrap().title, None);
    }

    #[test]
    fn command_result_formats_failure_without_a_recorded_line() {
        let mut emulator = emulator();
        for (exit_status, seconds, expected) in [
            (300, 133, "exit 300 · 2m 13s"),
            (-1, 3723, "exit -1 · 1h 02m"),
        ] {
            assert!(report_command_result(
                &mut emulator,
                RunningCommand::Unrecorded { cwd: "/".into() },
                Duration::from_secs(seconds),
                Some(exit_status),
            ));
            let result = emulator.statuses.aggregate().unwrap();
            assert_eq!(result.state, ProgramState::Error);
            assert_eq!(result.title, None);
            assert_eq!(result.message.as_deref(), Some(expected));
            assert!(!result.seen);
        }
    }

    #[test]
    fn a_prompt_keeps_a_command_result_but_the_next_start_and_terminal_reset_remove_it() {
        let mut emulator = emulator();
        emulator.shell_report_key = Some("test".into());
        assert!(report_command_result(
            &mut emulator,
            RunningCommand::Unrecorded { cwd: "/".into() },
            Duration::from_secs(11),
            Some(1),
        ));
        assert!(!process(&mut emulator, b"\x1b]133;A\x07").info_changed);
        assert!(emulator.statuses.aggregate().is_some());

        let next = b"\x1b]7502;event=start:nonce=test:cwd=2f\x07";
        assert!(process(&mut emulator, next).info_changed);
        assert_eq!(emulator.statuses.aggregate(), None);
        assert!(report_command_result(
            &mut emulator,
            RunningCommand::Unrecorded { cwd: "/".into() },
            Duration::from_secs(11),
            Some(0),
        ));
        assert!(process(&mut emulator, b"\x1bc").info_changed);
        assert_eq!(emulator.statuses.aggregate(), None);
    }

    #[test]
    fn marking_seen_removes_the_command_result_and_keeps_program_reports() {
        let mut emulator = emulator();
        process(&mut emulator, b"\x1b]7501;state=done:app=codex\x07");
        assert!(report_command_result(
            &mut emulator,
            RunningCommand::Unrecorded { cwd: "/".into() },
            Duration::from_secs(10),
            Some(1),
        ));
        assert_eq!(
            emulator.statuses.aggregate().unwrap().state,
            ProgramState::Error
        );
        emulator.statuses.mark_seen();
        let status = emulator.statuses.aggregate().unwrap();
        assert_eq!(status.state, ProgramState::Done);
        assert_eq!(status.app.as_deref(), Some("codex"));
        assert!(status.seen);
    }

    #[test]
    fn command_end_requires_a_matching_start_and_exit_status_to_show_a_result() {
        let mut emulator = emulator();
        assert!(!report_command_result(
            &mut emulator,
            RunningCommand::Unrecorded { cwd: "/".into() },
            Duration::from_secs(10),
            None,
        ));
        assert!(!emulator.apply_command_report(CommandReport::End(Some(1)), Instant::now()));
        assert_eq!(emulator.statuses.aggregate(), None);
    }

    #[test]
    fn status_query_reply_keeps_stream_order_with_device_attributes() {
        let out = process(&mut emulator(), b"\x1b]7501;?\x1b\\\x1b[c");
        assert_eq!(out.pty, [PROGRAM_STATUS_QUERY_REPLY, b"\x1b[?6c"].concat());

        let out = process(&mut emulator(), b"\x1b[c\x1b]7501;?\x07\x1b[c");
        assert_eq!(
            out.pty,
            [b"\x1b[?6c", PROGRAM_STATUS_QUERY_REPLY, b"\x1b[?6c"].concat()
        );

        let mut split = emulator();
        let first = process(&mut split, b"\x1b]7501;");
        let second = process(&mut split, b"?\x1b\\\x1b[c");
        assert!(first.pty.is_empty());
        assert_eq!(
            second.pty,
            [PROGRAM_STATUS_QUERY_REPLY, b"\x1b[?6c"].concat()
        );
    }

    #[test]
    fn title_clipboard_and_status_effects_are_reported() {
        let mut emulator = emulator();
        let out = process(
            &mut emulator,
            b"\x1b]2;hello\x07\x1b]52;c;aGk=\x07\x1b]52;c;?\x07",
        );
        assert!(out.info_changed);
        assert_eq!(emulator.title.as_deref(), Some("hello"));
        assert_eq!(out.clipboard, ["hi"]);
        assert!(out.pty.is_empty());

        let out = process(&mut emulator, b"\x1b]7501;state=working\x07");
        assert!(out.info_changed);
        assert_eq!(
            emulator.statuses.aggregate().map(|status| status.state),
            Some(ProgramState::Working)
        );

        let out = process(
            &mut emulator,
            b"\x1b]7501;state=done:id=a\x07\x1b]133;A\x07",
        );
        assert!(out.info_changed);
        assert_eq!(
            emulator.statuses.aggregate().map(|status| status.state),
            Some(ProgramState::Done)
        );

        process(&mut emulator, b"\x1bc");
        assert_eq!(emulator.statuses.aggregate(), None);
    }
}
