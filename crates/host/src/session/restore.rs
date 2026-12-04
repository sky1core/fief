use super::Session;
use crate::{lock, pty};
use fief_core::protocol::Resume;
use fief_external::{
    shell_integration::{CommandReport, RunningCommand},
    terminal::{self, submits_a_line},
};
use std::{fs::File, sync::atomic::Ordering, time::Duration};

pub(super) const TYPEAHEAD_POLL: Duration = Duration::from_millis(50);

pub(super) struct Restoring {
    resume: Resume,
    phase: RestorePhase,
}

enum RestorePhase {
    Untyped,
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
    pub(super) fn new(resume: Resume, typeahead: bool) -> Self {
        let phase = if typeahead {
            RestorePhase::Untyped
        } else {
            RestorePhase::Kept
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
            RestorePhase::Kept if command_running && self.typed.load(Ordering::Acquire) => {
                *restoring = None;
                live_resume
            }
            RestorePhase::AutoSubmitted { started: false } if shell_integration_active => {
                Some(restore.resume.clone())
            }
            RestorePhase::AutoSubmitted { .. } => live_resume,
            RestorePhase::Untyped | RestorePhase::Retype | RestorePhase::Kept => {
                Some(restore.resume.clone())
            }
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

    pub(super) fn type_restored_line(&self, master: &File) -> Typeahead {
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
        if multiline && !bracketed {
            return Typeahead::AwaitingPaste;
        }
        if !self.shell_line_editor(master) {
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

    fn shell_line_editor(&self, master: &File) -> bool {
        pty::foreground_group(master) == Some(self.pid)
            && pty::input_mode(master).is_some_and(|mode| line_editor_mode(&mode))
    }
}

pub(super) fn line_editor_mode(mode: &pty::InputMode) -> bool {
    !mode.canonical && (!mode.cr_to_nl || mode.nl_to_cr)
}
