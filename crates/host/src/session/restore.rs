use super::{Session, metadata::ForegroundTarget};
use crate::{lock, pty};
use fief_core::protocol::Resume;
use fief_external::{
    process_terminal::{InputMode, ProcessTerminal},
    shell_integration::{CommandReport, MultilineRestore, RunningCommand},
    terminal::{self, submits_a_line},
};
use std::{
    fs::File,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

pub(super) const TYPEAHEAD_POLL: Duration = Duration::from_millis(50);
const STARTUP_RESTORE_TARGET_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct StartupRestore {
    deadline: Instant,
    inner_shell: Option<ProcessTerminal>,
    checked_at_deadline: bool,
}

impl StartupRestore {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            deadline: now + STARTUP_RESTORE_TARGET_TIMEOUT,
            inner_shell: None,
            checked_at_deadline: false,
        }
    }

    fn readiness(
        &mut self,
        now: Instant,
        refresh: impl FnOnce(ProcessTerminal) -> Option<ForegroundTarget>,
        discover: impl FnOnce() -> ForegroundTarget,
        ready: impl Fn(ForegroundTarget) -> std::io::Result<Option<bool>>,
    ) -> std::io::Result<Option<bool>> {
        if (now < self.deadline || self.checked_at_deadline)
            && let Some(target) = self.inner_shell.and_then(refresh)
            && matches!(ready(target), Ok(Some(false)))
        {
            return Ok(Some(false));
        }
        let target = discover();
        let readiness = ready(target);
        self.inner_shell = if matches!(readiness, Ok(Some(false))) {
            target.inner_shell()
        } else {
            None
        };
        self.checked_at_deadline |= now >= self.deadline;
        readiness
    }
}

pub(super) struct Restoring {
    resume: Resume,
    phase: RestorePhase,
}

enum RestorePhase {
    Untyped,
    ShellPrefill,
    AutoSubmitted { started: bool },
    Retype,
    Kept,
}

impl RestorePhase {
    fn needs_typeahead(&self) -> bool {
        matches!(self, Self::Untyped | Self::Retype)
    }
}

impl Restoring {
    pub(super) fn new(resume: Resume, multiline_restore: Option<MultilineRestore>) -> Self {
        let phase = match multiline_restore {
            _ if !resume.line.contains(['\n', '\t']) => RestorePhase::Untyped,
            Some(MultilineRestore::Shell) => RestorePhase::ShellPrefill,
            Some(MultilineRestore::Paste) => RestorePhase::Untyped,
            None => RestorePhase::Kept,
        };
        Self { resume, phase }
    }
}

#[derive(PartialEq)]
pub(super) enum Typeahead {
    Waiting,
    AwaitingPaste,
    Ended,
}

impl Session {
    pub(super) fn record_input_for_restore(&self, bytes: &[u8]) {
        self.typed.store(true, Ordering::Release);
        let mut restoring = lock(&self.restoring);
        let Some(restore) = restoring.as_mut() else {
            return;
        };
        if submits_a_line(bytes) {
            *restoring = None;
        } else {
            match restore.phase {
                RestorePhase::Untyped => restore.phase = RestorePhase::Kept,
                RestorePhase::AutoSubmitted { .. } | RestorePhase::Retype if !bytes.is_empty() => {
                    *restoring = None;
                }
                _ => {}
            }
        }
    }

    pub(super) fn resume_for_save(
        &self,
        live_resume: Option<Resume>,
        command_running: bool,
        shell_integration_active: bool,
        observed_codex: bool,
    ) -> Option<Resume> {
        let mut restoring = lock(&self.restoring);
        let Some(restore) = restoring.as_mut() else {
            return live_resume;
        };
        if observed_codex {
            match &live_resume {
                Some(resume) if restore.resume != *resume => restore.resume = resume.clone(),
                None => *restoring = None,
                Some(_) => {}
            }
            return live_resume;
        }
        match restore.phase {
            RestorePhase::ShellPrefill | RestorePhase::Kept
                if command_running && self.typed.load(Ordering::Acquire) =>
            {
                *restoring = None;
                live_resume
            }
            RestorePhase::AutoSubmitted { started: false } if shell_integration_active => {
                Some(restore.resume.clone())
            }
            RestorePhase::AutoSubmitted { .. } => live_resume,
            RestorePhase::Untyped
            | RestorePhase::ShellPrefill
            | RestorePhase::Retype
            | RestorePhase::Kept => Some(restore.resume.clone()),
        }
    }

    pub(super) fn record_shell_report_for_restore(&self, report: &mut CommandReport) -> bool {
        let mut restoring = lock(&self.restoring);
        if let CommandReport::RestoredDuplicate(cwd) = report {
            let cwd = std::mem::take(cwd);
            let command = match restoring.as_ref() {
                Some(restore)
                    if matches!(
                        restore.phase,
                        RestorePhase::AutoSubmitted { started: false }
                    ) =>
                {
                    RunningCommand::Recorded(Resume {
                        cwd,
                        submit: false,
                        ..restore.resume.clone()
                    })
                }
                _ => RunningCommand::Unrecorded { cwd },
            };
            *report = CommandReport::Start(command);
        }
        if matches!(report, CommandReport::HistoryExcluded(_)) {
            *restoring = None;
            return false;
        }
        let Some(restore) = restoring.as_mut() else {
            return false;
        };
        let RestorePhase::AutoSubmitted { started } = &mut restore.phase else {
            return false;
        };
        match report {
            CommandReport::Start(RunningCommand::Recorded(_)) if !*started => {
                *started = true;
            }
            CommandReport::End(Some(_)) if *started => {
                restore.phase = RestorePhase::Retype;
                return true;
            }
            CommandReport::Start(_) => *restoring = None,
            CommandReport::End(None) if *started => {
                *restoring = None;
            }
            CommandReport::End(_)
            | CommandReport::WorkingDirectory(_)
            | CommandReport::RestoredDuplicate(_)
            | CommandReport::HistoryExcluded(_)
            | CommandReport::JobStarted(_) => {}
        }
        false
    }

    pub(super) fn restore_needs_typeahead(&self) -> bool {
        lock(&self.restoring)
            .as_ref()
            .is_some_and(|restore| restore.phase.needs_typeahead())
    }

    pub(super) fn cancel_restore_on_shell_exec(&self, typeahead_pending: bool) {
        let mut restoring = lock(&self.restoring);
        if typeahead_pending
            || restoring
                .as_ref()
                .is_some_and(|restore| matches!(restore.phase, RestorePhase::AutoSubmitted { .. }))
        {
            *restoring = None;
        }
    }

    pub(super) fn prepare_startup_replacement_restore(&self) -> bool {
        let mut restoring = lock(&self.restoring);
        let Some(restore) = restoring.as_mut() else {
            return false;
        };
        if matches!(restore.phase, RestorePhase::ShellPrefill)
            && !self.typed.load(Ordering::Acquire)
        {
            restore.phase = RestorePhase::Untyped;
        }
        restore.phase.needs_typeahead()
    }

    pub(super) fn type_restored_line(
        &self,
        master: &File,
        startup_target: Option<&mut StartupRestore>,
        now: Instant,
    ) -> Typeahead {
        let mut emulator = lock(&self.emulator);
        let mut restoring = lock(&self.restoring);
        let Some(restore) = restoring.as_mut() else {
            return Typeahead::Ended;
        };
        let resume = &restore.resume;
        let submit = match restore.phase {
            RestorePhase::Untyped => resume.submit,
            RestorePhase::Retype => false,
            _ => return Typeahead::Ended,
        };
        let bracketed = emulator.bracketed_paste_enabled();
        let multiline = resume.line.contains(['\n', '\t']);
        let waiting_for_paste = multiline && !bracketed;
        let startup_ready = if let Some(startup) = startup_target {
            let outer_group = pty::foreground_group(master);
            match startup.readiness(
                now,
                |terminal| ForegroundTarget::refresh_inner_shell(self.pid, terminal, outer_group),
                || self.startup_foreground_target(master, outer_group),
                |target| target.startup_restore_ready(master, waiting_for_paste),
            ) {
                Ok(Some(ready)) => Some(ready),
                Ok(None) if now < startup.deadline => return Typeahead::Waiting,
                Ok(None) | Err(_) => {
                    *restoring = None;
                    return Typeahead::Ended;
                }
            }
        } else {
            None
        };
        if waiting_for_paste {
            return Typeahead::AwaitingPaste;
        }
        let ready = match startup_ready {
            Some(ready) => ready,
            None => {
                shell_line_editor(master, self.pid) && !emulator.startup_shell_replaced(self.pid)
            }
        };
        if !ready {
            return Typeahead::Waiting;
        }
        let mut bytes = Vec::new();
        terminal::append_paste(&mut bytes, &resume.line, bracketed);
        let submit = submit && !multiline;
        if submit {
            bytes.push(b'\r');
        }
        emulator.expect_restored_name(resume);
        self.write_pty(bytes);
        if !submit {
            restore.phase = RestorePhase::Kept;
        } else if emulator.has_shell_integration() {
            restore.phase = RestorePhase::AutoSubmitted { started: false };
        } else {
            *restoring = None;
        }
        Typeahead::Ended
    }
}

pub(super) fn shell_line_editor(master: &File, pid: i32) -> bool {
    pty::foreground_group(master) == Some(pid)
        && pty::input_mode(master).is_some_and(|mode| line_editor_mode(&mode))
}

pub(super) fn line_editor_mode(mode: &InputMode) -> bool {
    !mode.canonical && (!mode.cr_to_nl || mode.nl_to_cr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_codex_picker_replaces_the_submitted_resume_in_saved_state() {
        let (stop, _stopped) = std::os::unix::net::UnixStream::pair().unwrap();
        let session = crate::session::tests::session(
            crate::session::tests::info().id,
            0,
            None,
            stop,
            fief_core::protocol::GridSize {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
        );
        let picker = Resume {
            line: "codex resume --model M".into(),
            cwd: "/work".into(),
            program_name: Some("codex".into()),
            submit: true,
        };
        *lock(&session.restoring) = Some(Restoring {
            resume: Resume {
                line: "codex resume 019abcde-f012-7abc-8def-0123456789ab --model M".into(),
                ..picker.clone()
            },
            phase: RestorePhase::AutoSubmitted { started: false },
        });
        assert_eq!(
            session.resume_for_save(Some(picker.clone()), true, true, true),
            Some(picker.clone())
        );
        assert_eq!(
            session.resume_for_save(None, true, true, false),
            Some(picker)
        );
    }

    #[test]
    fn startup_restore_reuses_a_waiting_shell_and_checks_replacements_before_typing() {
        let start = Instant::now();
        let mut startup = StartupRestore::new(start);
        let listening = ProcessTerminal {
            pid: 10,
            device: 5,
            foreground_group: Some(10),
        };
        let busy = ProcessTerminal {
            foreground_group: Some(11),
            ..listening
        };
        let replacement = ProcessTerminal {
            pid: 12,
            device: 6,
            foreground_group: Some(12),
        };
        let target = |terminal| ForegroundTarget::inner_terminal(Some(1), terminal, Some(true));
        let ready = |target: ForegroundTarget| {
            Ok(target
                .inner_shell()
                .map(|shell| shell.foreground_group == Some(shell.pid)))
        };

        assert_eq!(
            startup
                .readiness(start, |_| None, || target(busy), ready)
                .unwrap(),
            Some(false)
        );
        assert_eq!(
            startup
                .readiness(
                    start + TYPEAHEAD_POLL,
                    |previous| {
                        assert_eq!(previous, busy);
                        Some(target(busy))
                    },
                    || panic!("a known busy shell can be checked by PID"),
                    ready,
                )
                .unwrap(),
            Some(false),
        );
        assert_eq!(
            startup
                .readiness(
                    start + TYPEAHEAD_POLL * 2,
                    |_| Some(target(listening)),
                    || target(replacement),
                    ready,
                )
                .unwrap(),
            Some(true),
        );
        assert!(startup.inner_shell.is_none());

        let ambiguous = ForegroundTarget::inner_terminal(Some(1), replacement, None);
        assert_eq!(
            startup
                .readiness(start + TYPEAHEAD_POLL * 3, |_| None, || ambiguous, ready,)
                .unwrap(),
            None,
        );
        assert!(startup.inner_shell.is_none());

        startup.inner_shell = Some(busy);
        assert_eq!(
            startup
                .readiness(
                    start + STARTUP_RESTORE_TARGET_TIMEOUT,
                    |_| panic!("at the deadline check discovery before ending"),
                    || ambiguous,
                    ready,
                )
                .unwrap(),
            None,
        );
    }
}
