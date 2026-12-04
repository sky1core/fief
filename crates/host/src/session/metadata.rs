use super::{
    Session, SessionEvent, SessionEventHandler, ShutdownForeground, restore::line_editor_mode,
};
use crate::{lock, pty};
use fief_core::protocol::{AgentProgram, Resume, SessionInfo};
#[cfg(target_os = "linux")]
use fief_external::linux_process::process_cwd;
#[cfg(target_os = "macos")]
use fief_external::macos_process::process_cwd;
use fief_external::{
    conversation::{ConversationFile, FileVersion},
    foreground::{self, Foreground, RestoreLine, ShellGroupCommand},
    git::GitHeads,
    shell_integration::RunningCommand,
};
use std::{fs::File, path::PathBuf, sync::Arc};

pub(super) const PRIVATE_PROGRAM_LABEL: &str = "Running command";

fn foreground_details(
    foreground: Option<Foreground>,
    command: Option<&RunningCommand>,
) -> (Option<String>, Option<Resume>) {
    if matches!(command, Some(RunningCommand::HistoryExcluded)) {
        return (None, None);
    }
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
    let resume = match (probed_resume, recorded, command) {
        (Some(RestoreLine::Continuation(mut resume)), _, _) => {
            resume.program_name = recorded_name.cloned();
            Some(resume)
        }
        (_, Some(resume), _) => Some(resume.clone()),
        (Some(RestoreLine::Arguments(resume)), _, None) => Some(resume),
        _ => None,
    };
    (name, resume)
}

pub(super) struct ConversationRead {
    file: Arc<ConversationFile>,
    last_read: Option<FileVersion>,
}

#[derive(Default)]
pub(super) struct ForegroundProbe {
    #[cfg(target_os = "macos")]
    conversations: foreground::ConversationLookup,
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
    let linked_changed = conversation.as_ref().map(|read| read.file.as_ref()) != file.as_ref();
    let info_changed = cwd_changed
        || info.process != process
        || info.agent_program != agent_program
        || info.resume != resume
        || (linked_changed && info.agent.is_some());
    let changed = info_changed || linked_changed;
    if changed {
        if cwd_changed {
            info.git = None;
        }
        if linked_changed {
            *conversation = file.map(|file| ConversationRead {
                file: Arc::new(file),
                last_read: None,
            });
            info.agent = None;
        }
        info.cwd = cwd;
        info.process = process;
        info.agent_program = agent_program;
        info.resume = resume;
    }
    (changed, info_changed)
}

impl Session {
    pub(crate) fn current_cwd(&self) -> Option<PathBuf> {
        process_cwd(self.pid)
    }

    pub(crate) fn refresh_git(&self, heads: &mut GitHeads) -> bool {
        let cwd = {
            let info = lock(&self.info);
            if info.exit.is_some() {
                return false;
            }
            info.cwd.clone()
        };
        let git = cwd.as_deref().and_then(|cwd| heads.read_git_info(cwd));
        let mut info = lock(&self.info);
        if info.exit.is_none() && info.cwd == cwd && info.git != git {
            info.git = git;
            return true;
        }
        false
    }

    pub(crate) fn refresh_agent_status(&self) -> bool {
        let (file, last_read, status) = {
            let info = lock(&self.info);
            if info.exit.is_some() {
                return false;
            }
            let conversation = lock(&self.conversation);
            let Some(read) = conversation.as_ref() else {
                return false;
            };
            (
                read.file.clone(),
                read.last_read,
                info.agent.clone().unwrap_or_default(),
            )
        };
        let Some((version, status)) = file.read_status(last_read, status) else {
            return false;
        };
        let status = (status != Default::default()).then_some(status);
        let mut info = lock(&self.info);
        if info.exit.is_none()
            && let Some(read) = lock(&self.conversation).as_mut()
            && Arc::ptr_eq(&read.file, &file)
        {
            read.last_read = Some(version);
            let changed = info.agent != status;
            info.agent = status;
            return changed;
        }
        false
    }

    pub(crate) fn has_running_program(&self) -> bool {
        self.foreground_group().is_some_and(|group| {
            self.probe_program(group, self.displayed_shell_group_command(group))
                .is_some()
        })
    }

    pub(crate) fn running_program_for_close(&self) -> Option<String> {
        let reader = self.finalizing_pty.try_lock();
        let master = lock(&self.master).clone()?;
        let group = pty::foreground_group(&master)?;
        let foreground = self.probe_program(group, self.shell_group_command(group))?;
        let emulator = lock(&self.emulator);
        let history_excluded = matches!(
            emulator.reported_foreground_command(Some(group), self.pid),
            Some(RunningCommand::HistoryExcluded)
        );
        if history_excluded
            || (emulator.has_shell_integration()
                && (reader.is_err() || pty::read_pending(&*master)))
        {
            Some(PRIVATE_PROGRAM_LABEL.into())
        } else {
            foreground_details(Some(foreground), emulator.reported_command()).0
        }
    }

    fn probe_program(
        &self,
        group: libc::pid_t,
        shell_group_command: Option<ShellGroupCommand>,
    ) -> Option<Foreground> {
        foreground::probe(
            group,
            self.pid,
            &self.shell_name,
            shell_group_command,
            None,
            #[cfg(target_os = "macos")]
            None::<fn() -> _>,
            #[cfg(target_os = "macos")]
            |_| None,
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

    fn foreground_group(&self) -> Option<libc::pid_t> {
        lock(&self.master)
            .as_deref()
            .and_then(pty::foreground_group)
    }

    pub(crate) fn foreground_for_shutdown(&self) -> Option<ShutdownForeground> {
        let group = self.foreground_group()?;
        if group != self.pid {
            return Some(ShutdownForeground::Group(group));
        }
        #[cfg(target_os = "macos")]
        {
            let command = self.shell_group_command(group)?;
            if !command.start_pending
                && lock(&self.master)
                    .as_deref()
                    .and_then(pty::input_mode)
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

    pub(super) fn probe(
        self: &Arc<Self>,
        events: &SessionEventHandler<'_>,
        master: &File,
        group: Option<libc::pid_t>,
        mode: Option<pty::InputMode>,
        mut command_reports_unchanged: impl FnMut() -> bool,
        #[cfg(target_os = "macos")] poll: Option<(&mut ForegroundProbe, std::time::Instant)>,
    ) -> Option<bool> {
        if lock(&self.info).exit.is_some() {
            return Some(false);
        }
        if group != pty::foreground_group(master) {
            return None;
        }
        let history_excluded = matches!(
            lock(&self.emulator).probe_foreground_command(group, self.pid),
            Some(RunningCommand::HistoryExcluded)
        );
        let shell_group = group == Some(self.pid);
        let reports_may_have_changed = shell_group && lock(&self.emulator).has_shell_integration();
        let mut unchanged = true;
        let mut foreground_unchanged = || {
            unchanged = unchanged
                && (!reports_may_have_changed || command_reports_unchanged())
                && group == pty::foreground_group(master);
            unchanged
        };
        let cwd = self.current_cwd();
        #[cfg(target_os = "macos")]
        let (conversations, poll_at) = match poll {
            Some((probe, at)) => (Some(&mut probe.conversations), Some(at)),
            None => (None, None),
        };
        let mut foreground = group.filter(|_| !history_excluded).and_then(|group| {
            let restore = cwd
                .as_deref()
                .map(|cwd| (cwd, mode.as_ref().is_some_and(|mode| !mode.canonical)));
            foreground::probe(
                group,
                self.pid,
                &self.shell_name,
                self.displayed_shell_group_command(group),
                restore,
                #[cfg(target_os = "macos")]
                Some(|| foreground_unchanged().then_some(conversations).ok_or(())),
                #[cfg(target_os = "macos")]
                |probe| self.codex_claims.select(probe, &self.id, poll_at),
            )
        });
        if !foreground_unchanged() {
            return None;
        }
        let at_prompt = shell_group && mode.as_ref().is_some_and(line_editor_mode);
        let shell_busy = foreground.is_none() && !at_prompt;
        let (changed, info_changed, linked, reported_command_running, tracking_agent) = {
            let emulator = lock(&self.emulator);
            let command_running = emulator.reported_command().is_some();
            let reported_command = if history_excluded {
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
            let file = foreground
                .as_mut()
                .and_then(|probe| probe.conversation.take());
            let (process, live_resume) = foreground_details(foreground, reported_command);
            let shell_integration_active =
                command_running || emulator.active_shell_reference_at().is_some();
            let resume = if history_excluded {
                None
            } else {
                self.resume_for_save(
                    live_resume,
                    process.is_some() || command_running,
                    shell_integration_active,
                )
            };
            let mut info = lock(&self.info);
            if info.exit.is_some() {
                return Some(false);
            }
            let mut conversation = lock(&self.conversation);
            let (changed, info_changed) = update_foreground(
                &mut info,
                &mut conversation,
                cwd,
                process,
                agent_program,
                resume,
                file,
            );
            let linked = conversation
                .as_ref()
                .filter(|_| !changed)
                .map(|read| (read.file.clone(), read.last_read));
            (
                changed,
                info_changed,
                linked,
                command_running,
                agent_program.is_some(),
            )
        };
        if info_changed {
            events(SessionEvent::Changed(self));
        }
        if changed {
            events(SessionEvent::RequestMetadataRefresh);
        } else if linked.is_some_and(|(file, last_read)| file.has_updates(last_read)) {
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
        assert_eq!(
            GitHeads::default().read_git_info(&repo).unwrap().head,
            GitHead::Branch("second".into())
        );
    }

    #[test]
    fn unchanged_conversation_status_is_not_parsed_again() {
        let dir = Scratch::new();
        let path = dir.0.join("rollout.jsonl");
        let replacement = dir.0.join("replacement.jsonl");
        let contents = |model| {
            format!("{{\"type\":\"turn_context\",\"payload\":{{\"model\":\"{model}\"}}}}\n")
        };
        fs::write(&path, contents("model-a")).unwrap();
        let file = ConversationFile::Codex {
            path: path.clone(),
            thread_id: None,
        };
        let (version, status) = file.read_status(None, Default::default()).unwrap();
        assert_eq!(status.model.as_deref(), Some("model-a"));
        assert!(!file.has_updates(Some(version)));
        assert!(file.read_status(Some(version), status.clone()).is_none());

        fs::write(&replacement, contents("model-b")).unwrap();
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), mtime);
        assert!(file.has_updates(Some(version)));
        let (_, new_status) = file.read_status(Some(version), status).unwrap();
        assert_eq!(new_status.model.as_deref(), Some("model-b"));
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
            };
            assert_eq!(
                foreground_details(Some(foreground), command),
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
            };
            assert_eq!(
                foreground_details(Some(foreground), command.as_ref()),
                (shown_name.map(str::to_owned), expected)
            );
        }
    }
}
