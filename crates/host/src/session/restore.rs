use super::Session;
use crate::{lock, pty};
use fief_core::protocol::Resume;
use fief_external::{
    process_terminal::InputMode,
    shell_integration::{CommandReport, MultilineRestore, RunningCommand},
    terminal::{self, submits_a_line},
};
use std::{
    fs::File,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

pub(super) const TYPEAHEAD_POLL: Duration = Duration::from_millis(50);
pub(super) const STARTUP_RESTORE_TARGET_TIMEOUT: Duration = Duration::from_secs(5);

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
    ) -> Option<Resume> {
        let mut restoring = lock(&self.restoring);
        let Some(restore) = restoring.as_ref() else {
            return live_resume;
        };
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
        startup_target_deadline: Option<Instant>,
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
        let startup_ready = if let Some(deadline) = startup_target_deadline {
            let target = self.startup_foreground_target(master, pty::foreground_group(master));
            match target.startup_restore_ready(master, waiting_for_paste) {
                Ok(Some(ready)) => Some(ready),
                Ok(None) if now < deadline => return Typeahead::Waiting,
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
