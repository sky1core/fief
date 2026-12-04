use crate::{
    claude, codex,
    conversation::{ConversationFile, FileVersion},
    unix_command::typed_words,
};
#[cfg(target_os = "macos")]
use crate::{
    macos_process::{self, Invocation},
    unix_command::{path_lookup, program_name, shebang_interpreter},
};
use fief_core::protocol::{AgentProgram, Resume};
#[cfg(target_os = "macos")]
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStrExt,
    path::PathBuf,
};
use std::{path::Path, time::SystemTime};

#[derive(Clone)]
pub enum RestoreLine {
    Continuation(Resume),
    Arguments(Resume),
}

pub struct Foreground {
    pub name: String,
    pub resume: Option<RestoreLine>,
    pub started_by_shell: bool,
    pub conversation: Option<ConversationFile>,
    pub conversation_version: Option<FileVersion>,
}

pub struct ShellGroupCommand {
    pub reference_at: SystemTime,
    pub start_pending: bool,
}

pub fn shell_job_group(pid: i32) -> i32 {
    let group = unsafe { libc::getpgid(pid) };
    if group > 0 { group } else { pid }
}

#[cfg(target_os = "macos")]
fn is_current_shell_child(
    process: &macos_process::Process,
    shell_pid: i32,
    reference_at: SystemTime,
) -> bool {
    process.ppid == shell_pid && process.group == shell_pid && process.started_at() > reference_at
}

#[cfg(target_os = "macos")]
fn shell_child_ancestor<'a>(
    process: &'a macos_process::Process,
    shell_pid: i32,
    by_pid: &HashMap<i32, &'a macos_process::Process>,
) -> Option<&'a macos_process::Process> {
    std::iter::successors(Some(process), |process| {
        by_pid
            .get(&process.ppid)
            .copied()
            .filter(|parent| parent.pid > 0)
    })
    .take(by_pid.len())
    .find(|ancestor| ancestor.ppid == shell_pid)
}

#[cfg(target_os = "macos")]
pub fn current_shell_group_processes(
    shell_pid: i32,
    reference_at: SystemTime,
) -> Option<Vec<macos_process::ProcessIdentity>> {
    let processes = macos_process::processes()?;
    let by_pid: HashMap<_, _> = processes
        .iter()
        .map(|process| (process.pid, process))
        .collect();
    Some(
        processes
            .iter()
            .filter(|process| process.group == shell_pid && process.pid != shell_pid)
            .filter(|&process| {
                shell_child_ancestor(process, shell_pid, &by_pid)
                    .is_some_and(|child| is_current_shell_child(child, shell_pid, reference_at))
            })
            .map(Into::into)
            .collect(),
    )
}

#[cfg(target_os = "macos")]
pub fn surviving_group_name(group: i32, probed_name: Option<&str>) -> Option<String> {
    match macos_process::group_processes(group) {
        Some(members) => {
            if let Some(leader) = members.iter().find(|process| process.pid == group) {
                return Some(probed_name.unwrap_or(&leader.command).to_owned());
            }
            members.into_iter().next().map(|member| member.command)
        }
        None => Some(match probed_name {
            Some(name) => name.to_owned(),
            None => format!("process group {group}"),
        }),
    }
}

#[cfg(not(target_os = "macos"))]
pub fn surviving_group_name(group: i32, probed_name: Option<&str>) -> Option<String> {
    Some(match probed_name {
        Some(name) => name.to_owned(),
        None => crate::linux_process::process_name(group)
            .unwrap_or_else(|| format!("process group {group}")),
    })
}

#[cfg(not(target_os = "macos"))]
pub fn probe(
    group: i32,
    shell_pid: i32,
    shell_name: Option<&str>,
    _shell_group_command: Option<ShellGroupCommand>,
    restore: Option<(&Path, bool)>,
) -> Option<Foreground> {
    use crate::linux_process::{process_arguments, process_name};
    use std::os::unix::ffi::OsStrExt;
    let (name, resume) = if let Some((cwd, _)) = restore {
        let arguments = process_arguments(group)?;
        let name = crate::unix_command::program_name(arguments.first()?.as_bytes())?;
        let resume =
            typed_words(arguments.iter()).map(|words| RestoreLine::arguments(words.join(" "), cwd));
        (name, resume)
    } else {
        (process_name(group)?, None)
    };
    if group == shell_pid && shell_name == Some(name.as_str()) {
        return None;
    }
    Some(Foreground {
        name,
        resume,
        started_by_shell: false,
        conversation: None,
        conversation_version: None,
    })
}

impl Foreground {
    pub fn agent_program(&self) -> Option<AgentProgram> {
        match &self.conversation {
            Some(ConversationFile::Claude(_)) => Some(AgentProgram::Claude),
            Some(ConversationFile::Codex { .. }) => Some(AgentProgram::Codex),
            None if claude::is_program(&self.name) => Some(AgentProgram::Claude),
            None if codex::is_program(&self.name) => Some(AgentProgram::Codex),
            None => None,
        }
    }
}

#[cfg(test)]
#[test]
fn foreground_agent_program_uses_the_conversation_or_the_probed_name() {
    for (name, conversation, expected) in [
        ("claude", None, Some(AgentProgram::Claude)),
        ("codex", None, Some(AgentProgram::Codex)),
        ("zsh", None, None),
        ("claude-wrapper", None, None),
        (
            "wrapper",
            Some(ConversationFile::Claude("/history/claude.jsonl".into())),
            Some(AgentProgram::Claude),
        ),
        (
            "wrapper",
            Some(ConversationFile::Codex {
                path: "/history/codex.jsonl".into(),
                thread_id: None,
            }),
            Some(AgentProgram::Codex),
        ),
    ] {
        let foreground = Foreground {
            name: name.into(),
            resume: None,
            started_by_shell: true,
            conversation,
            conversation_version: None,
        };
        assert_eq!(foreground.agent_program(), expected);
    }
}

impl RestoreLine {
    pub(crate) fn arguments(line: String, cwd: &Path) -> Self {
        Self::Arguments(Resume {
            line,
            submit: false,
            cwd: cwd.to_owned(),
            program_name: None,
        })
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn continuation(line: String, submit: bool, cwd: &Path) -> Self {
        Self::Continuation(Resume {
            line,
            submit,
            cwd: cwd.to_owned(),
            program_name: None,
        })
    }
}

#[cfg(target_os = "macos")]
#[derive(Default)]
pub struct ForegroundCache {
    program: Option<RunningProgram>,
}

#[cfg(target_os = "macos")]
struct RunningProgram {
    execution: Option<macos_process::Execution>,
    invocation: Invocation,
    argv: Vec<OsString>,
    name: String,
    claude: Option<claude::Conversations>,
    restore: Option<(RestoreInputs, Option<RestoreLine>)>,
}

#[cfg(target_os = "macos")]
#[derive(PartialEq, Eq)]
enum RestoreInputs {
    Arguments(PathBuf),
    Claude(PathBuf, claude::Conversation),
    Codex(PathBuf, Option<OsString>, Option<(PathBuf, bool)>),
}

#[cfg(target_os = "macos")]
impl RunningProgram {
    fn read(process: &macos_process::Process) -> Option<Self> {
        let execution =
            macos_process::Execution::watch(process.pid, process.group, process.started_at());
        let invocation = macos_process::invocation(process.pid)?;
        let argv = typed_command(&invocation);
        let name = program_name(argv[0].as_bytes())?;
        let claude = if claude::is_program(&name) {
            claude::Conversations::new(&invocation, process.pid)
        } else {
            None
        };
        Some(Self {
            execution,
            invocation,
            argv,
            name,
            claude,
            restore: None,
        })
    }

    fn restore(&mut self, inputs: RestoreInputs) -> Option<RestoreLine> {
        if let Some((previous, line)) = &self.restore
            && previous == &inputs
        {
            return line.clone();
        }
        let resume = match &inputs {
            RestoreInputs::Arguments(cwd) => typed_words(self.argv.iter())
                .map(|words| RestoreLine::arguments(words.join(" "), cwd)),
            RestoreInputs::Claude(cwd, conversation) => {
                claude::resume(&self.argv, &self.invocation, conversation, cwd)
            }
            RestoreInputs::Codex(cwd, id, folder) => codex::resume_command(
                &self.argv,
                &self.invocation,
                cwd,
                id.as_ref(),
                folder.as_ref(),
            ),
        };
        self.restore = Some((inputs, resume.clone()));
        resume
    }
}

#[cfg(target_os = "macos")]
fn shell_group_foreground(
    processes: &[macos_process::Process],
    shell_pid: i32,
    command: ShellGroupCommand,
) -> Option<&macos_process::Process> {
    if command.start_pending {
        return processes
            .iter()
            .filter(|process| process.ppid == shell_pid)
            .min_by_key(|process| {
                let current = is_current_shell_child(process, shell_pid, command.reference_at);
                (!current, process.started_unix_us)
            });
    }

    let by_pid: HashMap<_, _> = processes
        .iter()
        .map(|process| (process.pid, process))
        .collect();
    processes
        .iter()
        .filter(|process| {
            process.group == shell_pid
                && process.pid != shell_pid
                && process.did_exec
                && process.started_at() > command.reference_at
        })
        .filter(|process| {
            shell_child_ancestor(process, shell_pid, &by_pid)
                .is_none_or(|child| is_current_shell_child(child, shell_pid, command.reference_at))
        })
        .min_by_key(|process| process.started_unix_us)
}

#[cfg(target_os = "macos")]
pub struct AgentLookup<'a> {
    pub confirm: &'a mut dyn FnMut() -> bool,
    pub select_codex: &'a mut dyn FnMut(codex::RolloutProbe<'_>) -> Option<codex::Rollout>,
    pub codex_cwd: &'a mut dyn FnMut(&codex::Rollout) -> Option<PathBuf>,
}

#[cfg(target_os = "macos")]
pub fn probe(
    group: i32,
    shell_pid: i32,
    shell_name: Option<&str>,
    shell_group_command: Option<ShellGroupCommand>,
    restore: Option<(&Path, bool)>,
    cache: &mut ForegroundCache,
    mut agent: Option<AgentLookup<'_>>,
) -> Option<Foreground> {
    let members = macos_process::group_processes(group)?;
    let probing_shell = group == shell_pid && shell_group_command.is_none();
    let process = match shell_group_command {
        Some(command) => Some(shell_group_foreground(&members, shell_pid, command)?),
        None => members.iter().find(|process| process.pid == group),
    };
    let shell_children = members
        .iter()
        .filter(|process| process.ppid == shell_pid)
        .count();
    let started_by_shell = shell_children > 0;
    let euid = unsafe { libc::geteuid() };
    let typed = process
        .filter(|process| process.euid == euid)
        .and_then(|process| {
            if cache.program.as_ref().is_none_or(|program| {
                !program.execution.as_ref().is_some_and(|execution| {
                    execution.matches(process.pid, process.group, process.started_at())
                })
            }) {
                cache.program = RunningProgram::read(process);
            }
            cache.program.as_mut()
        });
    let (Some(process), Some(program)) = (process, typed) else {
        cache.program = None;
        let process = process.or(members.first())?;
        return (!probing_shell || shell_name != Some(process.command.as_str())).then(|| {
            Foreground {
                name: process.command.clone(),
                resume: None,
                started_by_shell,
                conversation: None,
                conversation_version: None,
            }
        });
    };
    let name = program.name.clone();
    if probing_shell && shell_name == Some(name.as_str()) {
        return None;
    }
    let lookup_claude = agent.is_some() && claude::is_program(&name);
    let rollout_probe = agent
        .as_ref()
        .and_then(|_| codex::RolloutProbe::for_program(&name, group, &members));
    let lookup_codex = rollout_probe.is_some();
    let (claude, claude_version, rollout) = match agent.as_mut() {
        Some(agent) if lookup_claude => {
            if !(agent.confirm)() {
                return None;
            }
            let (conversation, version) = match program.claude.as_mut() {
                Some(lookup) => lookup.read(process),
                None => (claude::Conversation::Unregistered, None),
            };
            (Some(conversation), version, None)
        }
        Some(agent) if let Some(probe) = rollout_probe => {
            if !(agent.confirm)() {
                return None;
            }
            (None, None, (agent.select_codex)(probe))
        }
        _ => (None, None, None),
    };
    let resume = restore
        .filter(|_| shell_children <= 1 && shell_name != Some(name.as_str()))
        .and_then(|(cwd, raw_input)| {
            let inputs = match (raw_input, claude.as_ref(), lookup_codex) {
                (true, Some(conversation), _) => {
                    RestoreInputs::Claude(cwd.to_owned(), conversation.clone())
                }
                (true, None, true) => {
                    let id = rollout.as_ref().and_then(codex::Rollout::conversation_id);
                    let folder = id
                        .and_then(|_| (agent.as_mut()?.codex_cwd)(rollout.as_ref()?))
                        .and_then(|folder| codex::resume_folder(cwd, folder));
                    RestoreInputs::Codex(cwd.to_owned(), id.cloned(), folder)
                }
                _ => RestoreInputs::Arguments(cwd.to_owned()),
            };
            program.restore(inputs)
        });
    let conversation_version = claude_version.or_else(|| rollout.as_ref()?.version);
    let conversation = match claude {
        Some(claude::Conversation::Saved(_, path)) => Some(ConversationFile::Claude(path)),
        Some(_) => None,
        None => rollout.map(|rollout| rollout.conversation_file()),
    };
    Some(Foreground {
        name,
        resume,
        started_by_shell,
        conversation,
        conversation_version,
    })
}

#[cfg(target_os = "macos")]
fn typed_command(invocation: &Invocation) -> Vec<OsString> {
    let argv = &invocation.argv;
    let on_path = |name: &OsStr| path_lookup(invocation.var("PATH")?, name);
    let script_name = |script: &Path| -> Option<OsString> {
        let name = script.file_name()?;
        (script.is_absolute()
            && on_path(name)? == script
            && shebang_interpreter(script)? == program_name(argv[0].as_bytes())?)
        .then(|| name.to_owned())
    };
    if let Some(name) = codex::launched_name(invocation) {
        return [name]
            .into_iter()
            .chain(argv[1..].iter().cloned())
            .collect();
    }
    match argv
        .get(1)
        .and_then(|script| script_name(Path::new(script)))
    {
        Some(name) => [name]
            .into_iter()
            .chain(argv[2..].iter().cloned())
            .collect(),
        None => argv.clone(),
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::{claude::claude_options, codex::codex_resume_arguments};
    use std::{
        fs,
        os::unix::{ffi::OsStrExt, fs::PermissionsExt, process::CommandExt},
        process::Command,
        time::{Duration, UNIX_EPOCH},
    };

    fn shell_group_child(pid: i32, started_unix_us: u64, did_exec: bool) -> macos_process::Process {
        macos_process::Process {
            pid,
            ppid: 1,
            group: 1,
            euid: 0,
            did_exec,
            started_unix_us,
            command: String::new(),
        }
    }

    #[test]
    fn without_a_start_report_fork_only_children_and_old_jobs_are_ignored() {
        let members = [
            shell_group_child(2, 1, true),
            shell_group_child(3, 3, false),
            shell_group_child(4, 4, true),
        ];
        let foreground = |members| {
            shell_group_foreground(
                members,
                1,
                ShellGroupCommand {
                    reference_at: UNIX_EPOCH + Duration::from_micros(2),
                    start_pending: false,
                },
            )
            .map(|process| process.pid)
        };
        assert_eq!(foreground(&members[..2]), None);
        assert_eq!(foreground(&members), Some(4));
    }

    #[test]
    fn without_a_start_report_late_descendants_of_old_jobs_are_ignored() {
        let processes = [
            shell_group_child(2, 1, true),
            macos_process::Process {
                ppid: 2,
                ..shell_group_child(4, 4, true)
            },
            shell_group_child(3, 3, false),
            macos_process::Process {
                ppid: 3,
                ..shell_group_child(5, 5, true)
            },
        ];
        let foreground = |processes| {
            shell_group_foreground(
                processes,
                1,
                ShellGroupCommand {
                    reference_at: UNIX_EPOCH + Duration::from_micros(2),
                    start_pending: false,
                },
            )
            .map(|process| process.pid)
        };
        assert_eq!(foreground(&processes[..2]), None);
        assert_eq!(foreground(&processes), Some(5));
    }

    #[test]
    fn without_a_start_report_a_reparented_exec_member_counts() {
        let shell_pid = 2;
        let processes = [
            macos_process::Process {
                ppid: shell_pid,
                group: shell_pid,
                ..shell_group_child(5, 5, true)
            },
            macos_process::Process {
                ppid: shell_pid,
                group: shell_pid,
                ..shell_group_child(3, 3, false)
            },
            macos_process::Process {
                ppid: 1,
                group: shell_pid,
                ..shell_group_child(4, 4, true)
            },
        ];
        let foreground = |processes| {
            shell_group_foreground(
                processes,
                shell_pid,
                ShellGroupCommand {
                    reference_at: UNIX_EPOCH + Duration::from_micros(2),
                    start_pending: false,
                },
            )
            .map(|process| process.pid)
        };
        assert_eq!(foreground(&processes[1..]), Some(4));
        assert_eq!(foreground(&processes), Some(4));
    }

    #[test]
    fn a_parent_cycle_counts_as_a_missing_shell_child_ancestor() {
        let mut processes = [
            macos_process::Process {
                ppid: 3,
                ..shell_group_child(2, 3, true)
            },
            macos_process::Process {
                ppid: 2,
                ..shell_group_child(3, 4, true)
            },
        ];
        let foreground = |processes: &[macos_process::Process]| {
            shell_group_foreground(
                processes,
                1,
                ShellGroupCommand {
                    reference_at: UNIX_EPOCH + Duration::from_micros(2),
                    start_pending: false,
                },
            )
            .map(|process| process.pid)
        };
        let with_cycle = foreground(&processes);
        processes[1].ppid = 4;
        let with_missing_ancestor = foreground(&processes);
        assert_eq!(with_missing_ancestor, Some(2));
        assert_eq!(with_cycle, with_missing_ancestor);
    }

    #[test]
    fn with_a_start_report_children_that_have_not_execed_still_count() {
        let members = [
            shell_group_child(2, 1, false),
            shell_group_child(3, 3, false),
            shell_group_child(4, 4, true),
        ];
        let foreground = |members| {
            shell_group_foreground(
                members,
                1,
                ShellGroupCommand {
                    reference_at: UNIX_EPOCH + Duration::from_micros(2),
                    start_pending: true,
                },
            )
            .map(|process| process.pid)
        };
        assert_eq!(foreground(&members[..1]), Some(2));
        assert_eq!(foreground(&members), Some(3));
    }

    #[test]
    fn exec_replaces_a_cached_invocation_and_restore_line_without_changing_pid() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::Stdio;

        let cwd = tempfile::tempdir().unwrap();
        let mut child = Command::new("/bin/sh")
            .arg0("before-exec")
            .args(["-c", "echo ready; read line; exec /bin/cat"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        assert_eq!(line, "ready\n");
        let pid = child.id() as i32;
        let mut cache = ForegroundCache::default();
        let mut probe_once = || {
            probe(
                pid,
                std::process::id() as i32,
                None,
                None,
                Some((cwd.path(), false)),
                &mut cache,
                None,
            )
            .map(|foreground| (foreground.name, foreground.resume))
        };
        let before = probe_once();
        let stable = probe_once();
        writeln!(input, "exec now\nafter exec").unwrap();
        line.clear();
        output.read_line(&mut line).unwrap();
        let after = probe_once();
        drop(input);
        assert!(child.wait().unwrap().success());
        assert_eq!(line, "after exec\n");
        assert_eq!(
            before.as_ref().map(|(name, _)| name.as_str()),
            Some("before-exec")
        );
        assert_eq!(
            stable.as_ref().map(|(name, _)| name.as_str()),
            Some("before-exec")
        );
        assert!(matches!(after,
            Some((name, Some(RestoreLine::Arguments(resume))))
                if name == "cat" && resume.line == "/bin/cat" && resume.cwd == cwd.path()));
    }

    #[test]
    fn an_unconfirmed_codex_foreground_does_not_select_a_rollout() {
        let mut child = Command::new("/bin/sleep")
            .arg0("codex")
            .arg("5")
            .process_group(0)
            .spawn()
            .unwrap();
        let mut checked = false;
        let mut selected = false;
        let foreground = probe(
            child.id() as i32,
            std::process::id() as i32,
            Some("zsh"),
            None,
            None,
            &mut Default::default(),
            Some(AgentLookup {
                confirm: &mut || {
                    checked = true;
                    false
                },
                select_codex: &mut |_| {
                    selected = true;
                    None
                },
                codex_cwd: &mut |_| None,
            }),
        );
        child.kill().unwrap();
        child.wait().unwrap();

        assert!(checked);
        assert!(!selected);
        assert!(foreground.is_none());
    }

    #[test]
    fn only_option_lists_are_rebuilt_into_resume_commands() {
        const ID: &str = "0a1b2c3d-4e5f-4061-8723-456789abcdef";
        let words = |args: &[&str]| -> Vec<OsString> { args.iter().map(OsString::from).collect() };
        let claude = |args: &[&str]| {
            claude_options(&words(args)).map(|kept| {
                kept.into_iter()
                    .map(|word| word.to_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
        };
        let codex = |args: &[&str]| {
            codex_resume_arguments(&words(args), None, false).map(|kept| {
                kept.into_iter()
                    .map(|word| word.to_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(claude(&[]), Some(vec![]));
        assert_eq!(
            claude(&["--dangerously-skip-permissions", "--model=opus"]),
            Some(vec![
                "--dangerously-skip-permissions".into(),
                "--model=opus".into()
            ])
        );
        assert_eq!(
            claude(&["--continue", "--verbose", "--resume", ID, "--fork-session"]),
            Some(vec!["--verbose".into()])
        );
        assert_eq!(claude(&["--resume=x", "-r"]), Some(vec![]));
        assert_eq!(
            claude(&[
                "--model",
                "opus",
                "--add-dir",
                "../a",
                "../b",
                "-d",
                "--verbose"
            ]),
            Some(
                [
                    "--model",
                    "opus",
                    "--add-dir",
                    "../a",
                    "../b",
                    "-d",
                    "--verbose"
                ]
                .map(String::from)
                .to_vec()
            )
        );
        assert_eq!(claude(&["--model", "opus", "fix the bug"]), None);
        assert_eq!(claude(&["--verbose", "fix the bug"]), None);
        assert_eq!(claude(&["-r", "notes"]), None);
        assert_eq!(claude(&["fix the bug"]), None);
        assert_eq!(claude(&["--verbose", "--", "--resume"]), None);

        assert_eq!(codex(&[]), Some(vec![]));
        assert_eq!(
            codex(&["--no-alt-screen"]),
            Some(vec!["--no-alt-screen".into()])
        );
        assert_eq!(
            codex(&["resume", "--last", "--no-daemon"]),
            Some(vec!["--no-daemon".into()])
        );
        assert_eq!(
            codex(&["resume", ID, "--search"]),
            Some(vec![ID.into(), "--search".into()])
        );
        assert_eq!(codex(&["--no-daemon", "resume"]), None);
        assert_eq!(codex(&["--cd", "resume", "resume", "work"]), None);
        assert_eq!(codex(&["resume", "work"]), None);
        assert_eq!(
            codex(&["-m", "o3", "--search"]),
            Some(vec!["-m".into(), "o3".into(), "--search".into()])
        );
        assert_eq!(codex(&["-m", "o3", "fix the bug"]), None);
        assert_eq!(codex(&["--search", "fix the bug"]), None);
        assert_eq!(codex(&["--", "resume"]), None);
    }

    #[test]
    fn scripts_on_the_path_are_named_as_typed() {
        let dir = std::env::temp_dir().join(format!("fief-typed-{}", uuid::Uuid::new_v4()));
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let script = bin.join("agent");
        fs::write(&script, "#!/usr/bin/env node\n").unwrap();
        let invocation = |argv: &[&str], path: &Path| Invocation {
            argv: argv.iter().map(OsString::from).collect(),
            env: vec![OsString::from(format!("PATH={}", path.display()))],
        };
        let fifo = bin.join("pipe");
        let fifo_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o755) }, 0);
        let (sent, received) = std::sync::mpsc::channel();
        let pipe_invocation = invocation(&["node", fifo.to_str().unwrap()], &bin);
        std::thread::spawn(move || sent.send(typed_command(&pipe_invocation)).unwrap());
        assert_eq!(
            received.recv_timeout(std::time::Duration::from_secs(5)),
            Ok(vec![OsString::from("node"), fifo.clone().into_os_string()])
        );
        let script = script.to_str().unwrap();
        assert_eq!(
            typed_command(&invocation(&["node", script, "--x"], &bin)),
            ["node", script, "--x"]
        );
        fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            typed_command(&invocation(&["node", script, "--x"], &bin)),
            ["agent", "--x"]
        );
        assert_eq!(
            typed_command(&invocation(&["vim", script], &bin)),
            ["vim", script]
        );
        assert_eq!(
            typed_command(&invocation(&["node", script], &dir)),
            ["node", script]
        );

        let package = fs::canonicalize(&dir).unwrap().join("package");
        fs::create_dir_all(package.join("bin")).unwrap();
        fs::write(package.join("bin/codex.js"), "#!/usr/bin/env node\n").unwrap();
        fs::set_permissions(
            package.join("bin/codex.js"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink(package.join("bin/codex.js"), bin.join("codex")).unwrap();
        fs::create_dir_all(package.join("vendor")).unwrap();
        let native = package.join("vendor/codex");
        fs::write(&native, "").unwrap();
        let native = native.to_str().unwrap();
        let launched = |program: &str, root: &Path| Invocation {
            argv: [program, "resume"].iter().map(OsString::from).collect(),
            env: vec![
                OsString::from(format!("PATH={}", bin.display())),
                OsString::from(format!("CODEX_MANAGED_PACKAGE_ROOT={}", root.display())),
            ],
        };
        assert_eq!(
            typed_command(&launched(native, &package)),
            ["codex", "resume"]
        );
        assert_eq!(
            typed_command(&launched(native, &dir.join("other"))),
            [native, "resume"]
        );
        assert_eq!(
            typed_command(&invocation(&[native, "resume"], &bin)),
            [native, "resume"]
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
