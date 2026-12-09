use super::{
    Session, SessionEvent, SessionEventHandler, ShutdownForeground,
    restore::{line_editor_mode, shell_line_editor},
};
use crate::{lock, pty};
use fief_core::protocol::{AgentPlace, AgentProgram, GitInfo, QuitProgram, Resume, SessionInfo};
#[cfg(target_os = "macos")]
use fief_external::conversation::ConversationReader;
#[cfg(target_os = "linux")]
use fief_external::linux_process as process;
#[cfg(target_os = "macos")]
use fief_external::macos_process as process;
use fief_external::{
    codex,
    conversation::{ConversationFile, ConversationPlaceReader, FileVersion},
    foreground::{self, Foreground, RestoreLine, ShellGroupCommand},
    git::{GitHeads, worktree_for_file},
    process_terminal::{InputMode, ProcessTerminal, device_input_mode, pty_device},
    shell_integration::RunningCommand,
};
#[cfg(target_os = "macos")]
use std::sync::TryLockError;
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

pub(super) const PRIVATE_PROGRAM_LABEL: &str = "Running command";

pub(super) enum StartupShell {
    Waiting(PathBuf),
    Replaced,
}

impl StartupShell {
    pub(super) fn sample(pid: i32, executable: PathBuf) -> Self {
        if Self::is_replaced(pid, &executable) {
            Self::Replaced
        } else {
            Self::Waiting(executable)
        }
    }

    pub(super) fn is_replaced(pid: i32, executable: &Path) -> bool {
        process::process_executable(pid).is_some_and(|current| current != executable)
    }
}

pub(super) fn process_is_shell(pid: i32) -> Option<bool> {
    let executable = process::process_executable(pid)?;
    let name = executable.file_name()?.to_str()?;
    Some(matches!(
        name,
        "ash"
            | "bash"
            | "csh"
            | "dash"
            | "elvish"
            | "fish"
            | "ksh"
            | "nu"
            | "sh"
            | "tcsh"
            | "xonsh"
            | "zsh"
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ForegroundSource {
    Session,
    StartupProgram,
    StartupShell,
    InnerTerminal {
        terminal: ProcessTerminal,
        leader_is_shell: Option<bool>,
    },
}

#[derive(Clone, Copy)]
pub(super) struct ForegroundTarget {
    outer_group: Option<i32>,
    group: Option<i32>,
    shell_pid: i32,
    source: ForegroundSource,
}

impl ForegroundTarget {
    pub(super) fn running_group(self) -> Option<i32> {
        self.group.filter(|&group| {
            if group != self.shell_pid {
                return true;
            }
            match self.source {
                ForegroundSource::Session | ForegroundSource::StartupProgram => true,
                ForegroundSource::StartupShell => false,
                ForegroundSource::InnerTerminal {
                    leader_is_shell, ..
                } => leader_is_shell != Some(true),
            }
        })
    }

    pub(super) fn cwd(self) -> Option<PathBuf> {
        process::process_cwd(self.shell_pid)
    }

    pub(super) fn inner_terminal(
        outer_group: Option<i32>,
        terminal: ProcessTerminal,
        leader_is_shell: Option<bool>,
    ) -> Self {
        Self {
            outer_group,
            group: terminal.foreground_group,
            shell_pid: terminal.pid,
            source: ForegroundSource::InnerTerminal {
                terminal,
                leader_is_shell,
            },
        }
    }

    pub(super) fn inner_shell(self) -> Option<ProcessTerminal> {
        match self.source {
            ForegroundSource::InnerTerminal {
                terminal,
                leader_is_shell: Some(true),
            } => Some(terminal),
            _ => None,
        }
    }

    pub(super) fn refresh_inner_shell(
        parent: i32,
        previous: ProcessTerminal,
        outer_group: Option<i32>,
    ) -> Option<Self> {
        let terminal = process::child_terminal(parent, previous.pid)?;
        if terminal.device != previous.device || process_is_shell(terminal.pid) != Some(true) {
            return None;
        }
        Some(Self::inner_terminal(outer_group, terminal, Some(true)))
    }

    pub(super) fn startup_restore_ready(
        self,
        master: &File,
        waiting_for_paste: bool,
    ) -> io::Result<Option<bool>> {
        match self.source {
            ForegroundSource::InnerTerminal {
                terminal: inner,
                leader_is_shell: Some(true),
            } => Ok(Some(
                !waiting_for_paste
                    && inner.foreground_group == Some(inner.pid)
                    && line_editor_mode(&device_input_mode(inner.device)?),
            )),
            ForegroundSource::StartupShell => Ok(Some(
                !waiting_for_paste && shell_line_editor(master, self.shell_pid),
            )),
            ForegroundSource::InnerTerminal { .. }
            | ForegroundSource::StartupProgram
            | ForegroundSource::Session => Ok(None),
        }
    }
}

fn foreground_details(
    foreground: Option<Foreground>,
    command: Option<&RunningCommand>,
    cwd: Option<&Path>,
) -> (Option<String>, Option<Resume>, bool) {
    if matches!(command, Some(RunningCommand::HistoryExcluded)) {
        return (None, None, false);
    }
    let is_codex =
        foreground.as_ref().and_then(Foreground::agent_program) == Some(AgentProgram::Codex);
    let (process_name, probed_resume, started_by_shell) =
        foreground.map_or((None, None, false), |foreground| {
            (
                Some(foreground.name),
                foreground.resume,
                foreground.started_by_shell,
            )
        });
    let recorded = match command {
        Some(RunningCommand::Recorded(resume)) => Some(resume),
        _ => None,
    };
    let recorded_name = recorded
        .filter(|_| started_by_shell)
        .and_then(|resume| resume.program_name.as_ref());
    let name = process_name.map(|name| recorded_name.cloned().unwrap_or(name));
    if let Some(RestoreLine::Continuation(mut resume)) = probed_resume {
        resume.program_name = recorded_name.cloned();
        return (name, Some(resume), is_codex);
    }
    let picker = recorded
        .filter(|_| is_codex || probed_resume.is_none())
        .and_then(recorded_codex_picker)
        .or_else(|| {
            let picker = |cwd: &Path, line| Resume {
                line,
                cwd: cwd.to_owned(),
                submit: true,
                program_name: recorded_name.cloned(),
            };
            match &probed_resume {
                Some(RestoreLine::Arguments(resume)) if is_codex => {
                    codex::picker_from_command(&resume.line).map(|line| picker(&resume.cwd, line))
                }
                _ => None,
            }
            .or_else(|| {
                cwd.filter(|_| is_codex)
                    .map(|cwd| picker(cwd, codex::PICKER_COMMAND.into()))
            })
        });
    if is_codex || picker.is_some() {
        return (name, picker, true);
    }
    let resume = match (probed_resume, recorded, command) {
        (_, Some(resume), _) => Some(resume.clone()),
        (Some(RestoreLine::Arguments(resume)), _, None) => Some(resume),
        _ => None,
    };
    (name, resume, false)
}

fn recorded_codex_picker(resume: &Resume) -> Option<Resume> {
    let line = codex::picker_from_command(&resume.line).or_else(|| {
        resume
            .program_name
            .as_deref()
            .filter(|name| codex::is_program(name))
            .map(|_| codex::PICKER_COMMAND.to_owned())
    })?;
    Some(Resume {
        line,
        submit: true,
        ..resume.clone()
    })
}

fn shown_edit(
    group: Option<&GitInfo>,
    edited: impl IntoIterator<Item = GitInfo>,
) -> Option<GitInfo> {
    let mut same = None;
    for git in edited {
        if group.is_none_or(|group| group.root != git.root) {
            return Some(git);
        }
        same.get_or_insert(git);
    }
    same
}

pub(super) struct ConversationRead {
    linked: Arc<LinkedConversation>,
    observed: Option<FileVersion>,
    last_read: Option<FileVersion>,
}

struct LinkedConversation {
    file: ConversationFile,
    place: Mutex<ConversationPlaceReader>,
}

#[derive(Default)]
pub(super) struct ForegroundProbe {
    finalizing: bool,
    #[cfg(target_os = "macos")]
    cache: foreground::ForegroundCache,
    #[cfg(target_os = "macos")]
    codex_claims: crate::codex_claims::CodexClaims,
}

impl ForegroundProbe {
    pub(super) fn final_lookup() -> Self {
        Self {
            finalizing: true,
            ..Self::default()
        }
    }
}

fn update_foreground(
    info: &mut SessionInfo,
    conversation: &mut Option<ConversationRead>,
    cwd: Option<PathBuf>,
    process: Option<String>,
    agent_program: Option<AgentProgram>,
    resume: Option<Resume>,
    file: Option<ConversationFile>,
) -> (bool, bool) {
    let cwd_changed = info.cwd != cwd;
    let linked_changed = conversation.as_ref().map(|read| &read.linked.file) != file.as_ref();
    let agent_session_id = agent_program
        .and(file.as_ref())
        .and_then(ConversationFile::session_id);
    let info_changed = cwd_changed
        || info.process != process
        || info.agent_program != agent_program
        || info.agent_session_id.as_deref() != agent_session_id
        || info.resume != resume
        || (linked_changed && (info.agent.is_some() || info.agent_place.is_some()));
    let changed = info_changed || linked_changed;
    if changed {
        if cwd_changed {
            info.git = None;
        }
        info.agent_session_id = agent_session_id.map(str::to_owned);
        if linked_changed {
            *conversation = file.map(|file| ConversationRead {
                linked: Arc::new(LinkedConversation {
                    file,
                    place: Mutex::default(),
                }),
                observed: None,
                last_read: None,
            });
            info.agent = None;
            info.agent_place = None;
        }
        info.cwd = cwd;
        info.process = process;
        info.agent_program = agent_program;
        info.resume = resume;
    }
    (changed, info_changed)
}

impl Session {
    pub(super) fn foreground_target(
        &self,
        master: &File,
        outer_group: Option<i32>,
    ) -> ForegroundTarget {
        if lock(&self.emulator).startup_shell_replaced(self.pid) {
            return self.startup_foreground_target(master, outer_group);
        }
        ForegroundTarget {
            outer_group,
            group: outer_group,
            shell_pid: self.pid,
            source: ForegroundSource::Session,
        }
    }

    pub(super) fn startup_foreground_target(
        &self,
        master: &File,
        outer_group: Option<i32>,
    ) -> ForegroundTarget {
        if let Some(device) = pty_device(master)
            && let Some(children) = process::child_terminals(self.pid)
        {
            let mut terminals = children
                .into_iter()
                .filter(|terminal| terminal.device != device);
            if let (Some(inner), None) = (terminals.next(), terminals.next()) {
                return ForegroundTarget::inner_terminal(
                    outer_group,
                    inner,
                    process_is_shell(inner.pid),
                );
            }
        }
        let source = if process_is_shell(self.pid) == Some(true) {
            ForegroundSource::StartupShell
        } else {
            ForegroundSource::StartupProgram
        };
        ForegroundTarget {
            outer_group,
            group: outer_group,
            shell_pid: self.pid,
            source,
        }
    }

    pub(crate) fn refresh_git(&self, heads: &mut GitHeads, all_git: bool) -> bool {
        let (cwd, linked) = {
            let info = lock(&self.info);
            if info.exit.is_some() {
                return false;
            }
            let conversation = lock(&self.conversation);
            (
                all_git.then(|| info.cwd.clone()).flatten(),
                conversation.as_ref().map(|read| read.linked.clone()),
            )
        };
        let git = cwd.as_deref().and_then(|cwd| heads.read_git_info(cwd));
        let agent_place = linked.as_ref().and_then(|linked| {
            let place = lock(&linked.place);
            let (cwd, edited_worktrees) = place.paths()?;
            let git = heads.read_git_info(cwd);
            let edited_git = shown_edit(
                git.as_ref(),
                edited_worktrees
                    .iter()
                    .filter_map(|root| heads.read_git_info(root).filter(|git| &git.root == root)),
            );
            Some(AgentPlace {
                cwd: cwd.to_owned(),
                git,
                edited_git,
            })
        });
        let mut info = lock(&self.info);
        if info.exit.is_some() {
            return false;
        }
        let mut changed = false;
        if all_git && info.cwd == cwd && info.git != git {
            info.git = git;
            changed = true;
        }
        if info.agent_place != agent_place
            && let Some(linked) = &linked
            && lock(&self.conversation)
                .as_ref()
                .is_some_and(|read| Arc::ptr_eq(&read.linked, linked))
        {
            info.agent_place = agent_place;
            changed = true;
        }
        changed
    }

    pub(crate) fn refresh_agent_status(&self, output_requested: bool) -> (bool, bool) {
        let (linked, sampled) = {
            let info = lock(&self.info);
            if info.exit.is_some() {
                return (false, false);
            }
            let conversation = lock(&self.conversation);
            let Some(read) = conversation.as_ref() else {
                return (false, false);
            };
            (read.linked.clone(), read.observed)
        };
        let observed = match (&linked.file, sampled) {
            (ConversationFile::Codex { .. }, None) => return (false, false),
            (ConversationFile::Claude(_), _) if output_requested => None,
            (_, sampled) => sampled,
        };
        let Some((version, status)) = lock(&self.transcript)
            .read(&linked.file, observed)
            .map(|(version, details)| (version, details.status.clone()))
        else {
            return (false, false);
        };
        let place_changed = lock(&linked.place).read(&linked.file, version, worktree_for_file);
        let status = (status != Default::default()).then_some(status);
        let mut info = lock(&self.info);
        if info.exit.is_none()
            && let Some(read) = lock(&self.conversation).as_mut()
            && Arc::ptr_eq(&read.linked, &linked)
        {
            read.last_read = place_changed.map(|_| version);
            let changed = info.agent != status;
            info.agent = status;
            return (changed, place_changed.unwrap_or(false));
        }
        (false, false)
    }

    pub(crate) fn has_running_program(&self) -> bool {
        let Some(master) = lock(&self.master).clone() else {
            return false;
        };
        let target = self.foreground_target(&master, pty::foreground_group(&master));
        let command = (target.source == ForegroundSource::Session)
            .then(|| {
                target
                    .running_group()
                    .and_then(|group| self.displayed_shell_group_command(group))
            })
            .flatten();
        self.probe_program(target, command).is_some()
    }

    pub(crate) fn running_program_for_close(&self) -> Option<(String, i32)> {
        let reader = self.finalizing_pty.try_lock();
        let master = lock(&self.master).clone()?;
        let target = self.foreground_target(&master, pty::foreground_group(&master));
        let group = target.running_group()?;
        let shell_group_command = (target.source == ForegroundSource::Session)
            .then(|| self.shell_group_command(group))
            .flatten();
        let foreground = self.probe_program(target, shell_group_command)?;
        if target.source != ForegroundSource::Session {
            return Some((foreground.name, target.shell_pid));
        }
        let emulator = lock(&self.emulator);
        let history_excluded = matches!(
            emulator.reported_foreground_command(Some(group), self.pid),
            Some(RunningCommand::HistoryExcluded)
        );
        if history_excluded
            || (emulator.has_shell_integration()
                && (reader.is_err() || pty::read_pending(&*master)))
        {
            Some((PRIVATE_PROGRAM_LABEL.into(), target.shell_pid))
        } else {
            foreground_details(Some(foreground), emulator.reported_command(), None)
                .0
                .map(|name| (name, target.shell_pid))
        }
    }

    pub(crate) fn running_program_for_quit(&self) -> Option<QuitProgram> {
        let (program, shell_pid) = self.running_program_for_close()?;
        Some(QuitProgram {
            program,
            cwd: process::process_cwd(shell_pid),
        })
    }

    fn probe_program(
        &self,
        target: ForegroundTarget,
        shell_group_command: Option<ShellGroupCommand>,
    ) -> Option<Foreground> {
        foreground::probe(
            target.running_group()?,
            target.shell_pid,
            (target.source == ForegroundSource::Session).then_some(self.shell_name.as_str()),
            shell_group_command,
            None,
            #[cfg(target_os = "macos")]
            &mut Default::default(),
            #[cfg(target_os = "macos")]
            None,
        )
    }

    pub(super) fn history_excluded_program(&self, group: libc::pid_t) -> bool {
        matches!(
            lock(&self.emulator).reported_foreground_command(Some(group), self.pid),
            Some(RunningCommand::HistoryExcluded)
        )
    }

    fn displayed_shell_group_command(&self, group: libc::pid_t) -> Option<ShellGroupCommand> {
        self.shell_group_command(group)
            .filter(|command| command.start_pending)
    }

    fn shell_group_command(&self, group: libc::pid_t) -> Option<ShellGroupCommand> {
        if group != self.pid {
            return None;
        }
        let emulator = lock(&self.emulator);
        Some(ShellGroupCommand {
            reference_at: emulator.active_shell_reference_at()?,
            start_pending: emulator.reported_command().is_some(),
        })
    }

    pub(crate) fn foreground_for_shutdown(&self) -> Option<ShutdownForeground> {
        let master = lock(&self.master).clone()?;
        let target = self.foreground_target(&master, pty::foreground_group(&master));
        let group = target.running_group()?;
        if group == target.shell_pid
            && matches!(target.source, ForegroundSource::InnerTerminal { .. })
        {
            return None;
        }
        if group != self.pid {
            return Some(ShutdownForeground::Group(group));
        }
        #[cfg(target_os = "macos")]
        {
            let command = self.shell_group_command(group)?;
            if !command.start_pending
                && pty::input_mode(&master)
                    .as_ref()
                    .is_some_and(line_editor_mode)
            {
                return None;
            }
            let processes =
                foreground::current_shell_group_processes(self.pid, command.reference_at)?;
            if !processes.is_empty() {
                return Some(ShutdownForeground::Processes(processes));
            }
        }
        None
    }

    pub(super) fn recorded_codex_picker(&self, target: ForegroundTarget) -> Option<Resume> {
        if target.source != ForegroundSource::Session {
            return None;
        }
        let emulator = lock(&self.emulator);
        let RunningCommand::Recorded(resume) =
            emulator.reported_foreground_command(target.running_group(), self.pid)?
        else {
            return None;
        };
        recorded_codex_picker(resume)
    }

    fn lock_pty_for_probe(&self, finalizing: bool) -> Option<MutexGuard<'_, bool>> {
        let pty = lock(&self.finalizing_pty);
        (*pty == finalizing).then_some(pty)
    }

    pub(super) fn probe(
        self: &Arc<Self>,
        events: &SessionEventHandler<'_>,
        target: ForegroundTarget,
        mode: Option<InputMode>,
        mut command_reports_unchanged: impl FnMut(&File) -> bool,
        probe: &mut ForegroundProbe,
    ) -> Option<bool> {
        let finalizing = probe.finalizing;
        let pty = self.lock_pty_for_probe(finalizing)?;
        if lock(&self.info).exit.is_some() {
            return Some(false);
        }
        let group = target.running_group();
        let original_shell = target.source == ForegroundSource::Session;
        let history_excluded = original_shell
            && matches!(
                lock(&self.emulator).probe_foreground_command(group, self.pid),
                Some(RunningCommand::HistoryExcluded)
            );
        let shell_group = target.group == Some(target.shell_pid);
        let reports_may_have_changed =
            original_shell && shell_group && lock(&self.emulator).has_shell_integration();
        drop(pty);
        let mut unchanged = true;
        let mut foreground_unchanged = |master: &File| {
            unchanged = unchanged
                && (!reports_may_have_changed || command_reports_unchanged(master))
                && target.outer_group == pty::foreground_group(master)
                && match target.source {
                    ForegroundSource::InnerTerminal {
                        terminal: inner, ..
                    } => process::child_terminal(self.pid, inner.pid) == Some(inner),
                    _ => true,
                };
            unchanged
        };
        let cwd = target.cwd();
        let mut foreground = group.filter(|_| !history_excluded).and_then(|group| {
            let restore = cwd.as_deref().and_then(|cwd| match target.source {
                ForegroundSource::StartupProgram => None,
                ForegroundSource::InnerTerminal { terminal, .. } => {
                    match device_input_mode(terminal.device) {
                        Ok(mode) => Some((cwd, !mode.canonical)),
                        Err(_) => None,
                    }
                }
                ForegroundSource::Session | ForegroundSource::StartupShell => {
                    Some((cwd, mode.as_ref().is_some_and(|mode| !mode.canonical)))
                }
            });
            #[cfg(target_os = "linux")]
            let restore = restore.filter(|_| target.source != ForegroundSource::Session);
            foreground::probe(
                group,
                target.shell_pid,
                original_shell.then_some(self.shell_name.as_str()),
                original_shell
                    .then(|| self.displayed_shell_group_command(group))
                    .flatten(),
                restore,
                #[cfg(target_os = "macos")]
                &mut probe.cache,
                #[cfg(target_os = "macos")]
                Some(foreground::AgentLookup {
                    confirm: &mut || {
                        let Some(_pty) = self.lock_pty_for_probe(finalizing) else {
                            return false;
                        };
                        let master = lock(&self.master).clone();
                        master.as_deref().is_some_and(&mut foreground_unchanged)
                    },
                    select_codex: &mut |rollout| {
                        let title = lock(&self.emulator).title_with_time();
                        crate::codex_claims::select(
                            rollout,
                            title.as_ref().map(|(title, time)| (title.as_str(), *time)),
                            &mut probe.codex_claims,
                        )
                    },
                    codex_cwd: &mut |rollout| {
                        let read_cwd = |transcript: &mut ConversationReader| {
                            transcript
                                .read(&rollout.conversation_file(), rollout.version)?
                                .1
                                .cwd
                                .clone()
                        };
                        let mut transcript = if finalizing {
                            match self.transcript.try_lock() {
                                Ok(transcript) => transcript,
                                Err(TryLockError::Poisoned(error)) => error.into_inner(),
                                Err(TryLockError::WouldBlock) => {
                                    return read_cwd(&mut ConversationReader::default());
                                }
                            }
                        } else {
                            lock(&self.transcript)
                        };
                        read_cwd(&mut transcript)
                    },
                }),
            )
        });
        let pty = self.lock_pty_for_probe(finalizing)?;
        let confirmed = {
            let master = lock(&self.master).clone()?;
            foreground_unchanged(&master)
        };
        if !confirmed {
            return None;
        }
        let at_prompt = shell_group
            && match target.source {
                ForegroundSource::InnerTerminal {
                    leader_is_shell, ..
                } => leader_is_shell == Some(true),
                _ => mode.as_ref().is_some_and(line_editor_mode),
            };
        let shell_busy = foreground.is_none() && !at_prompt;
        let (
            changed,
            info_changed,
            status_pending,
            unlinked,
            reported_command_running,
            tracking_agent,
        ) = {
            let emulator = lock(&self.emulator);
            let command_running = original_shell && emulator.reported_command().is_some();
            let reported_command = if !original_shell {
                None
            } else if history_excluded {
                Some(&RunningCommand::HistoryExcluded)
            } else {
                emulator.reported_foreground_command(group, self.pid)
            };
            let history_excluded =
                matches!(reported_command, Some(RunningCommand::HistoryExcluded));
            if history_excluded {
                foreground = None;
            }
            let agent_program = foreground.as_ref().and_then(Foreground::agent_program);
            let observed = foreground
                .as_ref()
                .and_then(|probe| probe.conversation_version);
            let file = foreground
                .as_mut()
                .and_then(|probe| probe.conversation.take());
            let (process, live_resume, observed_codex) =
                foreground_details(foreground, reported_command, cwd.as_deref());
            let cwd = cwd.or_else(|| {
                live_resume
                    .as_ref()
                    .filter(|_| observed_codex)
                    .map(|resume| resume.cwd.clone())
            });
            let shell_integration_active =
                command_running || emulator.active_shell_reference_at().is_some();
            let resume = if history_excluded || target.source == ForegroundSource::StartupProgram {
                None
            } else {
                self.resume_for_save(
                    live_resume,
                    process.is_some() || command_running,
                    shell_integration_active,
                    observed_codex,
                )
            };
            let mut info = lock(&self.info);
            if info.exit.is_some() {
                return Some(false);
            }
            let mut conversation = lock(&self.conversation);
            let unlinked = conversation.is_some() && file.is_none();
            let (changed, info_changed) = update_foreground(
                &mut info,
                &mut conversation,
                cwd,
                process,
                agent_program,
                resume,
                file,
            );
            let status_pending = conversation.as_mut().is_some_and(|read| {
                read.observed = observed;
                observed.is_none() || observed != read.last_read
            });
            (
                changed,
                info_changed,
                status_pending,
                unlinked,
                command_running && emulator.has_shell_integration(),
                agent_program.is_some(),
            )
        };
        drop(pty);
        if unlinked && !finalizing {
            lock(&self.transcript).clear();
        }
        if info_changed {
            events(SessionEvent::Changed(self));
        }
        if changed {
            events(SessionEvent::RequestMetadataRefresh(self));
        } else if status_pending {
            events(SessionEvent::RequestAgentStatusRefresh(self));
        }
        Some(shell_busy || tracking_agent || reported_command_running)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::info;
    use fief_core::protocol::GitHead;
    use std::{fs, os::unix::fs::symlink};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("fief-metadata-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn only_a_confirmed_inner_shell_is_excluded_from_its_own_foreground_group() {
        let pid = 42;
        let terminal = ProcessTerminal {
            pid,
            device: 1,
            foreground_group: Some(pid),
        };
        for (leader_is_shell, expected) in [
            (Some(true), None),
            (Some(false), Some(pid)),
            (None, Some(pid)),
        ] {
            let target = ForegroundTarget {
                outer_group: Some(43),
                group: terminal.foreground_group,
                shell_pid: pid,
                source: ForegroundSource::InnerTerminal {
                    terminal,
                    leader_is_shell,
                },
            };
            assert_eq!(target.running_group(), expected);
        }
    }

    #[test]
    fn identical_foreground_results_leave_metadata_unchanged() {
        let mut info = info();
        let mut conversation = None;
        let mut apply = || {
            update_foreground(
                &mut info,
                &mut conversation,
                Some("/work".into()),
                Some("codex".into()),
                Some(AgentProgram::Codex),
                None,
                Some(ConversationFile::Codex {
                    path: "/work/rollout.jsonl".into(),
                    thread_id: None,
                }),
            )
        };
        assert_eq!(apply(), (true, true));
        assert_eq!(apply(), (false, false));
        assert_eq!(apply(), (false, false));
    }

    #[test]
    fn each_foreground_result_field_can_trigger_refresh() {
        let cwd = Some(PathBuf::from("/work"));
        let process = Some(String::from("codex"));
        let resume = Some(Resume {
            line: "codex resume".into(),
            submit: true,
            cwd: "/work".into(),
            program_name: None,
        });
        let file = Some(ConversationFile::Codex {
            path: "/work/rollout.jsonl".into(),
            thread_id: None,
        });
        for (cwd, process, agent_program, resume, file, visible) in [
            (cwd, None, None, None, None, true),
            (None, process, None, None, None, true),
            (None, None, Some(AgentProgram::Claude), None, None, true),
            (None, None, None, resume, None, true),
            (None, None, None, None, file, false),
        ] {
            assert_eq!(
                update_foreground(
                    &mut info(),
                    &mut None,
                    cwd,
                    process,
                    agent_program,
                    resume,
                    file
                ),
                (true, visible)
            );
        }
    }

    #[test]
    fn switching_agent_programs_or_clearing_the_agent_updates_session_info() {
        let mut info = info();
        let mut conversation = None;
        for expected in [Some(AgentProgram::Claude), Some(AgentProgram::Codex), None] {
            assert_eq!(
                update_foreground(
                    &mut info,
                    &mut conversation,
                    None,
                    None,
                    expected,
                    None,
                    None
                ),
                (true, true)
            );
            assert_eq!(info.agent_program, expected);
        }
    }

    #[test]
    fn publishes_only_the_confirmed_running_agent_session_id() {
        let mut info = info();
        let mut conversation = None;
        let claude_id = "2e8280d4-e4f2-467c-87db-b704871ea088";
        let codex_id = "2a3933ac-95ea-4c01-83bc-dc93ff7e844e";
        let claude = ConversationFile::Claude(format!("/transcripts/{claude_id}.jsonl").into());
        let codex = |thread_id| ConversationFile::Codex {
            path: "/rollouts/rollout-distinct-filename.jsonl".into(),
            thread_id,
        };
        for (program, file, expected) in [
            (Some(AgentProgram::Claude), None, None),
            (Some(AgentProgram::Claude), Some(claude), Some(claude_id)),
            (Some(AgentProgram::Codex), Some(codex(None)), None),
            (
                Some(AgentProgram::Codex),
                Some(codex(Some(codex_id.into()))),
                Some(codex_id),
            ),
            (None, None, None),
        ] {
            assert_eq!(
                update_foreground(
                    &mut info,
                    &mut conversation,
                    None,
                    None,
                    program,
                    None,
                    file
                ),
                (true, true)
            );
            assert_eq!(info.agent_session_id.as_deref(), expected);
        }
    }

    #[test]
    fn a_patch_over_several_worktrees_shows_one_that_differs_from_the_group() {
        let git = |root: &str| GitInfo {
            root: root.into(),
            repository: Path::new(root).join(".git"),
            repo: root.trim_start_matches('/').into(),
            worktree: None,
            head: GitHead::Branch("main".into()),
        };
        let group = git("/a-group");
        let both = || [git("/a-group"), git("/b-other")];
        assert_eq!(shown_edit(Some(&group), both()), Some(git("/b-other")));
        assert_eq!(
            shown_edit(Some(&group), [git("/a-group")]),
            Some(group.clone())
        );
        assert_eq!(shown_edit(None, both()), Some(git("/a-group")));
        assert_eq!(shown_edit(Some(&group), []), None);
    }

    #[test]
    fn agent_place_keeps_the_last_git_edit_and_clears_when_unlinked() {
        use fief_core::protocol::{GridSize, SessionId};
        use std::{io::Write, os::unix::net::UnixStream};

        let scratch = Scratch::new();
        let repo = scratch.0.join("repo");
        let edited = scratch.0.join("edited");
        for (path, branch) in [(&repo, "main"), (&edited, "edit")] {
            let git = path.join(".git");
            fs::create_dir_all(&git).unwrap();
            fs::write(git.join("HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
        }
        let path = scratch.0.join("conversation.jsonl");
        let mut file = File::create(&path).unwrap();
        let edit = |path: PathBuf| {
            format!(r#"{{"cwd":{repo:?},"toolUseResult":{{"filePath":{path:?}}}}}"#)
        };
        writeln!(file, "{}", edit(edited.join("file.rs"))).unwrap();
        writeln!(file, "{}", edit(scratch.0.join("outside.txt"))).unwrap();

        let (stop, _stopped) = UnixStream::pair().unwrap();
        let session = crate::session::tests::session(
            SessionId("place".into()),
            0,
            None,
            stop,
            GridSize {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
        );
        let shell = scratch.0.join("shell");
        let set_foreground = |program: Option<AgentProgram>, file| {
            update_foreground(
                &mut lock(&session.info),
                &mut lock(&session.conversation),
                Some(shell.clone()),
                program.map(|_| "claude".to_owned()),
                program,
                None,
                file,
            )
        };
        let mut heads = GitHeads::default();
        let claude = Some(AgentProgram::Claude);
        let confirmed = || Some(ConversationFile::Claude(path.clone()));

        for unlinked_program in [claude, None] {
            assert!(set_foreground(claude, confirmed()).0);
            assert!(session.refresh_agent_status(true).1);
            assert!(session.refresh_git(&mut heads, true));
            let info = session.info();
            let place = info.agent_place.unwrap();
            assert_eq!(info.cwd.as_deref(), Some(shell.as_path()));
            assert_eq!(place.cwd, repo);
            assert_eq!(place.git.unwrap().head, GitHead::Branch("main".into()));
            assert_eq!(place.edited_git.unwrap().root, edited);

            writeln!(file, "{}", edit(scratch.0.join("another.txt"))).unwrap();
            assert!(!session.refresh_agent_status(true).1);
            fs::write(edited.join(".git/HEAD"), "ref: refs/heads/renamed\n").unwrap();
            heads.begin_round();
            session.refresh_git(&mut heads, true);
            assert_eq!(
                session.info().agent_place.unwrap().edited_git.unwrap().head,
                GitHead::Branch("renamed".into())
            );

            assert!(set_foreground(unlinked_program, None).1);
            assert_eq!(session.info().agent_place, None);
            assert!(!session.refresh_agent_status(true).1);
        }
    }

    #[test]
    fn a_refresh_reuses_head_for_cwds_with_the_same_git_directory() {
        let dir = Scratch::new();
        let repo = dir.0.join("repo");
        let alias = dir.0.join("alias");
        let head = repo.join(".git/HEAD");
        fs::create_dir_all(head.parent().unwrap()).unwrap();
        fs::create_dir(repo.join("subdir")).unwrap();
        symlink(&repo, &alias).unwrap();
        let mut refresh = GitHeads::default();
        fs::write(&head, "ref: refs/heads/first\n").unwrap();
        assert_eq!(
            refresh.read_git_info(&repo).unwrap().head,
            GitHead::Branch("first".into())
        );
        fs::write(&head, "ref: refs/heads/second\n").unwrap();
        let info = refresh.read_git_info(&alias.join("subdir")).unwrap();
        assert_eq!(info.repo, "alias");
        assert_eq!(info.root, alias);
        assert_eq!(info.head, GitHead::Branch("first".into()));
        refresh.begin_round();
        assert_eq!(
            refresh.read_git_info(&repo).unwrap().head,
            GitHead::Branch("second".into())
        );
        assert_eq!(
            refresh.read_git_info(&alias).unwrap().head,
            GitHead::Branch("second".into())
        );
    }

    #[test]
    fn the_next_refresh_reads_new_head_and_repo_layout_for_the_same_cwd() {
        let dir = Scratch::new();
        let cwd = dir.0.join("nested");
        let head = dir.0.join(".git/HEAD");
        fs::create_dir(&cwd).unwrap();
        fs::create_dir(head.parent().unwrap()).unwrap();
        fs::write(&head, "ref: refs/heads/first\n").unwrap();
        let mut refresh = GitHeads::default();
        let first = refresh.read_git_info(&cwd).unwrap();
        assert_eq!(first.head, GitHead::Branch("first".into()));

        let replacement = head.with_file_name("HEAD.lock");
        fs::write(&replacement, "ref: refs/heads/other\n").unwrap();
        let modified = fs::metadata(&head).unwrap().modified().unwrap();
        fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        fs::rename(replacement, &head).unwrap();
        refresh.begin_round();
        let second = refresh.read_git_info(&cwd).unwrap();
        assert_eq!(second.head, GitHead::Branch("other".into()));

        fs::create_dir(cwd.join(".git")).unwrap();
        fs::write(cwd.join(".git/HEAD"), "ref: refs/heads/nested\n").unwrap();
        assert_eq!(refresh.read_git_info(&cwd).unwrap(), second);
        refresh.begin_round();
        let nested = refresh.read_git_info(&cwd).unwrap();
        assert_eq!(nested.root, cwd);
        assert_eq!(nested.head, GitHead::Branch("nested".into()));
    }

    #[test]
    fn only_a_foreground_job_started_by_the_session_shell_uses_the_recorded_name() {
        let continuation = Resume {
            line: "claude --resume a".into(),
            submit: true,
            cwd: "/work".into(),
            program_name: None,
        };
        let recorded = RunningCommand::Recorded(Resume {
            line: "agent-wrap".into(),
            submit: false,
            cwd: "/work".into(),
            program_name: Some("agent-wrap".into()),
        });
        for (started_by_shell, command, shown_name, saved_name) in [
            (
                true,
                Some(&recorded),
                Some("agent-wrap"),
                Some("agent-wrap"),
            ),
            (false, Some(&recorded), Some("claude"), None),
            (
                true,
                Some(&RunningCommand::Unrecorded { cwd: "/".into() }),
                Some("claude"),
                None,
            ),
            (true, Some(&RunningCommand::HistoryExcluded), None, None),
            (true, None, Some("claude"), None),
        ] {
            let foreground = Foreground {
                name: "claude".into(),
                resume: Some(RestoreLine::Continuation(continuation.clone())),
                started_by_shell,
                conversation: None,
                conversation_version: None,
            };
            let (name, resume, _) = foreground_details(Some(foreground), command, None);
            assert_eq!(
                (name, resume),
                (
                    shown_name.map(str::to_owned),
                    (!matches!(command, Some(RunningCommand::HistoryExcluded))).then(|| Resume {
                        program_name: saved_name.map(str::to_owned),
                        ..continuation.clone()
                    })
                )
            );
        }
    }

    #[test]
    fn recorded_codex_uses_the_picker_when_the_foreground_query_fails() {
        for (line, picker) in [
            ("codex resume A", "codex resume"),
            (
                "CODEX_HOME='/work/profile dir' '/work/my tools/codex' --model M1 resume A --model=M2 --image shot.png",
                "CODEX_HOME='/work/profile dir' '/work/my tools/codex' --model M1 resume --model=M2",
            ),
        ] {
            let recorded = Resume {
                line: line.into(),
                submit: false,
                cwd: "/work".into(),
                program_name: Some("codex".into()),
            };
            let command = RunningCommand::Recorded(recorded.clone());
            for foreground in [
                None,
                Some(Foreground {
                    name: "codex".into(),
                    resume: None,
                    started_by_shell: true,
                    conversation: None,
                    conversation_version: None,
                }),
            ] {
                let (_, resume, observed_codex) =
                    foreground_details(foreground, Some(&command), None);
                assert!(observed_codex);
                assert_eq!(
                    resume,
                    Some(Resume {
                        line: picker.into(),
                        submit: true,
                        ..recorded.clone()
                    })
                );
            }
        }
    }

    #[test]
    fn wrapped_codex_history_uses_the_picker_when_the_foreground_query_fails() {
        for (line, picker) in [
            (
                "command codex --model M resume A 'a prompt' --image shot.png",
                "codex --model M resume",
            ),
            ("env codex resume A --profile P", "codex resume --profile P"),
            (
                "env OTHER=ignored CODEX_HOME='/work/profile dir' codex --model M resume A --image shot.png",
                "CODEX_HOME='/work/profile dir' codex --model M resume",
            ),
        ] {
            let recorded = Resume {
                line: line.into(),
                submit: false,
                cwd: "/work".into(),
                program_name: None,
            };
            let command = RunningCommand::Recorded(recorded.clone());
            let (_, resume, observed_codex) = foreground_details(None, Some(&command), None);
            assert_eq!(
                resume,
                Some(Resume {
                    line: picker.into(),
                    submit: true,
                    ..recorded
                })
            );
            assert!(observed_codex);
        }

        let recorded = Resume {
            line: "env -i codex resume A".into(),
            submit: false,
            cwd: "/work".into(),
            program_name: None,
        };
        let command = RunningCommand::Recorded(recorded.clone());
        assert_eq!(
            foreground_details(None, Some(&command), None),
            (None, Some(recorded), false)
        );
    }

    #[test]
    fn recorded_and_unrecorded_commands_take_precedence_over_foreground_arguments() {
        let recorded = Resume {
            line: "sleep 30".into(),
            submit: false,
            cwd: "/work".into(),
            program_name: Some("sleep".into()),
        };
        let arguments = Resume {
            line: "'sleep' '30'".into(),
            program_name: None,
            ..recorded.clone()
        };
        for (command, shown_name, expected) in [
            (
                Some(RunningCommand::Recorded(recorded.clone())),
                Some("sleep"),
                Some(recorded),
            ),
            (Some(RunningCommand::HistoryExcluded), None, None),
            (
                Some(RunningCommand::Unrecorded { cwd: "/".into() }),
                Some("argv-name"),
                None,
            ),
            (None, Some("argv-name"), Some(arguments.clone())),
        ] {
            let foreground = Foreground {
                name: "argv-name".into(),
                resume: Some(RestoreLine::Arguments(arguments.clone())),
                started_by_shell: true,
                conversation: None,
                conversation_version: None,
            };
            let (name, resume, _) = foreground_details(Some(foreground), command.as_ref(), None);
            assert_eq!((name, resume), (shown_name.map(str::to_owned), expected));
        }
    }
}
