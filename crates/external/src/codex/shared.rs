use super::{Rollout, is_program, is_rollout, read_session_meta};
use crate::{
    cli_options::conversation_id,
    conversation::{FileVersion, ParsedFile},
    macos_process::{self, Invocation, Process},
};
use std::{
    collections::HashMap,
    ffi::OsString,
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Default)]
pub struct RolloutHeaderCache(ParsedFile<Option<OsString>>);

pub struct RolloutProbe<'a> {
    pid: i32,
    members: &'a [Process],
    invocation: &'a Invocation,
}

pub struct OpenRollout {
    path: PathBuf,
    device: u32,
    inode: u64,
}

impl<'a> RolloutProbe<'a> {
    pub(crate) fn for_program(
        name: &str,
        pid: i32,
        members: &'a [Process],
        invocation: &'a Invocation,
    ) -> Option<Self> {
        is_program(name).then_some(Self {
            pid,
            members,
            invocation,
        })
    }

    pub fn process_identity(&self) -> Option<(i32, SystemTime)> {
        self.members
            .iter()
            .find(|process| process.pid == self.pid)
            .map(|process| (process.pid, process.started_at()))
    }

    pub fn codex_home(&self) -> Option<PathBuf> {
        let home = if let Some(home) = self.invocation.var("CODEX_HOME").filter(|v| !v.is_empty()) {
            PathBuf::from(home)
        } else {
            Path::new(self.invocation.var("HOME").filter(|v| !v.is_empty())?).join(".codex")
        };
        if home.is_absolute() {
            Some(home)
        } else {
            Some(macos_process::process_cwd(self.pid)?.join(home))
        }
    }

    pub fn open_rollouts(&self) -> Option<Vec<OpenRollout>> {
        let mut rollouts = Vec::<OpenRollout>::new();
        let mut by_pid = None;
        for member in self.members {
            if member.pid != self.pid && member.ppid != self.pid {
                let by_pid = by_pid.get_or_insert_with(|| {
                    self.members
                        .iter()
                        .map(|process| (process.pid, process.ppid))
                        .collect::<HashMap<_, _>>()
                });
                if !std::iter::successors(Some(member.ppid), |pid| by_pid.get(pid).copied())
                    .take(by_pid.len())
                    .any(|pid| pid == self.pid)
                {
                    continue;
                }
            }
            let result = macos_process::visit_open_files(member.pid, |path, device, inode| {
                if is_rollout(&path)
                    && !rollouts
                        .iter()
                        .any(|file| (file.device, file.inode) == (device, inode))
                {
                    rollouts.push(OpenRollout {
                        path,
                        device,
                        inode,
                    });
                    if rollouts.len() == 2 {
                        return ControlFlow::Break(());
                    }
                }
                ControlFlow::Continue(())
            })?;
            if result.is_break() {
                break;
            }
        }
        Some(rollouts)
    }
}

impl OpenRollout {
    fn matches(&self, version: FileVersion) -> bool {
        let (device, inode) = version.identity();
        device as u32 == self.device && inode == self.inode
    }

    pub fn read(self, cache: &mut RolloutHeaderCache) -> Option<Rollout> {
        cache.read(&self.path, |version| self.matches(version))
    }
}

impl RolloutHeaderCache {
    pub(super) fn read(
        &mut self,
        path: &Path,
        matches: impl Fn(FileVersion) -> bool,
    ) -> Option<Rollout> {
        let (version, id) = self.0.read(path, |file, version| {
            if !matches(version) {
                return None;
            }
            Some(
                read_session_meta(file)
                    .ok()?
                    .map(|meta| OsString::from(meta.id))
                    .filter(conversation_id),
            )
        })?;
        if !matches(version) {
            return None;
        }
        Some(Rollout {
            path: path.to_owned(),
            version: Some(version),
            id: Some(id.clone()?),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::tests::{Scratch, THREAD_ID, write_rollout};
    use std::{
        fs,
        io::{BufRead, BufReader},
        os::unix::process::CommandExt,
        path::Path,
        process::{Child, Command, Stdio},
    };

    #[test]
    fn a_non_codex_foreground_does_not_probe_for_a_rollout() {
        let invocation = Invocation {
            argv: vec![],
            env: vec![],
        };
        assert!(RolloutProbe::for_program("sleep", 42, &[], &invocation).is_none());
        assert!(RolloutProbe::for_program("codex", 42, &[], &invocation).is_some());
    }

    #[test]
    fn codex_home_comes_from_the_invocation() {
        for (env, expected) in [
            (vec!["CODEX_HOME=/custom", "HOME=/user"], Some("/custom")),
            (vec!["CODEX_HOME=", "HOME=/user"], Some("/user/.codex")),
            (vec!["HOME=/user"], Some("/user/.codex")),
            (vec!["CODEX_HOME=", "HOME="], None),
            (vec![], None),
        ] {
            let invocation = Invocation {
                argv: vec![],
                env: env.into_iter().map(OsString::from).collect(),
            };
            let probe = RolloutProbe::for_program("codex", 42, &[], &invocation).unwrap();
            assert_eq!(probe.codex_home(), expected.map(PathBuf::from));
        }
    }

    fn hold_open(path: &Path) -> Child {
        let mut member = Command::new("/bin/sh")
            .args([
                "-c",
                "exec 7>>\"$1\"; printf 'ready\\n'; read line || :",
                "sh",
            ])
            .arg(path)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(member.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "ready\n");
        member
    }

    #[test]
    fn only_the_foreground_codex_subtree_can_select_a_same_group_rollout() {
        use crate::foreground::{AgentLookup, RestoreLine, ShellGroupCommand, probe};
        use std::{io::Write, time::SystemTime};

        let scratch = Scratch::new();
        let shell_file = scratch.0.join("rollout-shell.jsonl");
        let descendant_file = scratch.0.join("rollout-descendant.jsonl");
        write_rollout(&shell_file, &scratch.0, &[]);
        write_rollout(&descendant_file, &scratch.0, &[]);

        for (command, resume_line) in [
            ("exec -a codex /bin/cat", "codex resume".to_owned()),
            (
                r#"exec -a codex /bin/zsh -fc '/bin/zsh -fc "$2" zsh "$1"; :' codex "$1" "$2""#,
                format!("codex resume {THREAD_ID}"),
            ),
        ] {
            let reference_at = SystemTime::now();
            let mut shell = Command::new("/bin/zsh")
                .args([
                    "-fc",
                    r#"unsetopt MONITOR; exec 7>>"$1"; shift; /bin/zsh -fc "$@" 7>&-; :"#,
                    "zsh",
                ])
                .arg(&shell_file)
                .args([command, "zsh"])
                .arg(&descendant_file)
                .arg(r#"/bin/cat 8>>"$1"; :"#)
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = shell.stdin.take().unwrap();
            let mut output = BufReader::new(shell.stdout.take().unwrap());
            writeln!(input, "codex ready").unwrap();
            let mut ready = String::new();
            output.read_line(&mut ready).unwrap();

            let group = shell.id() as i32;
            let mut headers = RolloutHeaderCache::default();
            let foreground = probe(
                group,
                group,
                Some("zsh"),
                Some(ShellGroupCommand {
                    reference_at,
                    start_pending: false,
                }),
                Some((&scratch.0, false)),
                &mut Default::default(),
                Some(AgentLookup {
                    confirm: &mut || true,
                    select_codex: &mut |probe| {
                        let [file] = probe.open_rollouts()?.try_into().ok()?;
                        file.read(&mut headers)
                    },
                    codex_cwd: &mut |_| None,
                }),
            );
            drop(input);
            assert!(shell.wait().unwrap().success());

            assert_eq!(ready, "codex ready\n");
            let foreground = foreground.unwrap();
            assert_eq!(foreground.name, "codex");
            assert!(
                matches!(foreground.resume, Some(RestoreLine::Continuation(resume))
                if resume.line == resume_line && resume.submit)
            );
            if resume_line == "codex resume" {
                assert!(foreground.conversation.is_none());
            } else {
                assert!(matches!(foreground.conversation,
                    Some(crate::conversation::ConversationFile::Codex { path, .. })
                    if path.file_name() == descendant_file.file_name()));
            }
        }
    }

    #[test]
    fn a_failed_group_member_query_makes_the_rollout_observation_incomplete() {
        let scratch = Scratch::new();
        let path = scratch.0.join("rollout-group.jsonl");
        let mut member = hold_open(&path);
        let group = member.id() as i32;
        let invocation = macos_process::invocation(group).unwrap();
        let mut members = macos_process::group_processes(group).unwrap();
        let observed = RolloutProbe::for_program("codex", group, &members, &invocation)
            .unwrap()
            .open_rollouts();
        members.push(Process {
            pid: i32::MAX,
            ppid: group,
            group,
            euid: members[0].euid,
            did_exec: true,
            started_unix_us: members[0].started_unix_us,
            command: "unavailable".into(),
        });
        let incomplete = RolloutProbe::for_program("codex", group, &members, &invocation)
            .unwrap()
            .open_rollouts();
        drop(member.stdin.take());
        assert!(member.wait().unwrap().success());
        assert_eq!(observed.unwrap().len(), 1);
        assert!(incomplete.is_none());
    }

    #[test]
    fn a_rollout_requires_a_complete_header_on_the_observed_file() {
        let scratch = Scratch::new();
        let path = scratch.0.join("rollout-group.jsonl");
        let mut member = hold_open(&path);
        let group = member.id() as i32;
        let invocation = macos_process::invocation(group).unwrap();
        let members = macos_process::group_processes(group).unwrap();
        let probe = RolloutProbe::for_program("codex", group, &members, &invocation).unwrap();
        let observed = || probe.open_rollouts().unwrap().pop().unwrap();
        let mut cache = RolloutHeaderCache::default();
        let incomplete = observed().read(&mut cache);
        write_rollout(&path, &scratch.0, &[]);
        let complete = observed().read(&mut cache);

        let old_file = observed();
        let replacement = scratch.0.join("replacement.jsonl");
        write_rollout(&replacement, &scratch.0, &[]);
        fs::rename(replacement, path).unwrap();
        let replaced = old_file.read(&mut cache);
        drop(member.stdin.take());
        assert!(member.wait().unwrap().success());

        assert!(incomplete.is_none());
        assert_eq!(complete.unwrap().conversation_id().unwrap(), THREAD_ID);
        assert!(replaced.is_none());
    }
}
