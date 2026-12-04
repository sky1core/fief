use super::{
    Rollout, SessionMeta, is_program, is_rollout, read_session_meta, split_resume, terminal_folder,
};
use crate::{
    conversation::ParsedFile,
    macos_process::{self, Process, UserProcess},
};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Clone)]
pub struct Terminal {
    pub pid: i32,
    pub group: i32,
    pub started_at: SystemTime,
    pub session_pid: Option<i32>,
    pub folder: Option<PathBuf>,
    pub sessions_dir: Option<PathBuf>,
    pub command_id: Option<uuid::Uuid>,
}

#[derive(Default)]
pub struct RolloutFiles(HashMap<PathBuf, ParsedFile<Option<SessionMeta>>>);

impl RolloutFiles {
    pub fn retain_observed(&mut self, observation: &RolloutObservation) {
        self.0.retain(|path, _| {
            observation.held.paths.contains_key(path)
                || observation
                    .extra_groups
                    .values()
                    .any(|held| held.paths.contains_key(path))
        });
    }
}

impl Terminal {
    fn read(process: &UserProcess) -> Self {
        let pid = process.pid;
        let mut terminal = Self {
            pid,
            group: process.group,
            started_at: process.started_at,
            session_pid: macos_process::session_id(pid),
            folder: None,
            sessions_dir: None,
            command_id: None,
        };
        let Some((cwd, invocation)) =
            macos_process::process_cwd(pid).zip(macos_process::invocation(pid))
        else {
            return terminal;
        };
        let folder = terminal_folder(&cwd, &invocation.argv);
        let home = match invocation.var("CODEX_HOME") {
            Some(home) if !home.is_empty() => Some(cwd.join(home)),
            Some(_) => None,
            None => invocation
                .var("HOME")
                .map(Path::new)
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".codex")),
        };
        terminal.sessions_dir = home
            .and_then(|home| fs::canonicalize(home).ok())
            .map(|home| home.join("sessions"));
        terminal.folder = folder;
        terminal.command_id = command_id(&invocation.argv[1..]);
        terminal
    }
}

pub struct Candidate {
    pub rollout: Rollout,
    pub modified_at: SystemTime,
    pub terminal_holders: Vec<i32>,
    pub matching_folders: Vec<PathBuf>,
    pub codex_tui: bool,
}

impl Candidate {
    fn read(
        path: &Path,
        terminal_holders: Vec<i32>,
        folders: &HashSet<&Path>,
        files: &mut RolloutFiles,
    ) -> Option<Self> {
        let parsed = files
            .0
            .entry(path.to_owned())
            .or_default()
            .read(path, |file, _| read_session_meta(file).ok());
        let (modified_at, meta) = match parsed {
            Some((version, meta)) => (version.modified(), meta.as_ref()),
            None => (fs::metadata(path).ok()?.modified().ok()?, None),
        };
        if meta.is_none() && terminal_holders.is_empty() {
            return None;
        }
        let mut matching_folders = Vec::new();
        if let Some(meta) = meta
            && meta.cwd.is_absolute()
            && let Ok(cwd) = meta.cwd.canonicalize()
        {
            matching_folders.extend(
                folders
                    .iter()
                    .filter(|&&folder| {
                        cwd == folder
                            || super::verify_linked_worktree(&cwd, &meta.id, folder).is_some()
                    })
                    .map(|&folder| folder.to_owned()),
            );
        }
        let codex_tui = meta
            .as_ref()
            .is_some_and(|meta| meta.originator == "codex-tui");
        Some(Self {
            rollout: Rollout {
                path: path.to_owned(),
                id: meta.map(|meta| meta.id.clone().into()),
            },
            modified_at,
            terminal_holders,
            matching_folders,
            codex_tui,
        })
    }

    pub fn matches_folder(&self, terminal: &Terminal) -> bool {
        terminal
            .folder
            .as_ref()
            .is_some_and(|folder| self.matching_folders.contains(folder))
    }

    pub fn matches_command(&self, terminal: &Terminal) -> bool {
        terminal.command_id.is_some_and(|id| {
            self.rollout
                .id
                .as_ref()
                .and_then(|id| id.to_str())
                .is_some_and(|id_text| uuid::Uuid::parse_str(id_text) == Ok(id))
        })
    }

    pub fn matches_session_format(&self, terminal: &Terminal) -> bool {
        self.codex_tui && terminal.in_sessions(&self.rollout.path)
    }
}

impl Terminal {
    fn in_sessions(&self, path: &Path) -> bool {
        self.sessions_dir
            .as_ref()
            .is_some_and(|dir| path.starts_with(dir))
    }
}

pub struct RolloutSnapshot {
    pub target: Terminal,
    pub peers: Vec<Terminal>,
    pub candidates: Vec<Candidate>,
    pub direct_count: usize,
}

#[derive(Clone)]
pub struct HeldRollouts {
    paths: HashMap<PathBuf, HashSet<i32>>,
    terminal_groups: HashSet<i32>,
    group_members: HashMap<i32, HashSet<(i32, u64)>>,
    complete: bool,
    observed_at: SystemTime,
}

impl HeldRollouts {
    pub fn collect(known_processes: HashSet<(i32, SystemTime)>) -> Option<Self> {
        let processes = codex_processes(known_processes)?;
        let groups = terminal_groups(&processes);
        Some(Self::read(&processes, groups, None))
    }

    fn read(
        processes: &[UserProcess],
        terminal_groups: HashSet<i32>,
        foreground: Option<&RolloutProbe<'_>>,
    ) -> Self {
        let mut holders: HashMap<_, _> = processes.iter().map(|p| (p.pid, p.group)).collect();
        let mut group_members = HashMap::new();
        let mut complete = true;
        for &group in &terminal_groups {
            let queried_members;
            let members = if let Some(probe) = foreground.filter(|probe| probe.group == group) {
                probe.members
            } else {
                queried_members = macos_process::group_processes(group);
                let Some(members) = queried_members.as_deref() else {
                    complete = false;
                    continue;
                };
                members
            };
            group_members.insert(
                group,
                members.iter().map(|p| (p.pid, p.started_unix_us)).collect(),
            );
            holders.extend(members.iter().map(|p| (p.pid, group)));
        }
        let mut paths = HashMap::<PathBuf, HashSet<i32>>::new();
        for (pid, group) in holders {
            let Some(files) = macos_process::writable_files(pid) else {
                complete = false;
                continue;
            };
            for path in files.filter(|path| is_rollout(path)) {
                paths.entry(path).or_default().insert(group);
            }
        }
        Self {
            paths,
            terminal_groups,
            group_members,
            complete,
            observed_at: SystemTime::now(),
        }
    }

    pub fn complete_shared_paths(&self) -> Option<(HashSet<&Path>, SystemTime)> {
        self.complete.then(|| {
            let paths = self
                .paths
                .iter()
                .filter(|(_, groups)| !groups.is_subset(&self.terminal_groups))
                .map(|(path, _)| path.as_path())
                .collect();
            (paths, self.observed_at)
        })
    }

    pub fn observed_closed(&self, path: &Path) -> bool {
        self.complete && !self.paths.contains_key(path)
    }

    fn replace_group(&mut self, group: i32, extra: &Self) {
        self.paths.retain(|_, groups| {
            groups.remove(&group);
            !groups.is_empty()
        });
        self.complete &= extra.complete;
        self.observed_at = self.observed_at.max(extra.observed_at);
        self.terminal_groups.insert(group);
        if let Some(members) = extra.group_members.get(&group) {
            self.group_members.insert(group, members.clone());
        }
        for (path, groups) in &extra.paths {
            self.paths.entry(path.clone()).or_default().extend(groups);
        }
    }

    fn covers(&self, probe: &RolloutProbe<'_>) -> bool {
        self.group_members.get(&probe.group).is_some_and(|members| {
            members.len() == probe.members.len()
                && probe
                    .members
                    .iter()
                    .all(|p| members.contains(&(p.pid, p.started_unix_us)))
        })
    }
}

fn codex_processes(known_processes: HashSet<(i32, SystemTime)>) -> Option<Vec<UserProcess>> {
    let euid = unsafe { libc::geteuid() };
    let mut processes = macos_process::user_processes(euid, "codex")?;
    for (pid, started_at) in known_processes {
        if !processes.iter().any(|p| p.pid == pid)
            && let Some(process) = macos_process::process_for_user(pid, euid)
            && process.has_controlling_terminal
            && process.started_at == started_at
        {
            processes.push(process);
        }
    }
    Some(processes)
}

fn terminal_groups(processes: &[UserProcess]) -> HashSet<i32> {
    processes
        .iter()
        .filter(|p| p.has_controlling_terminal)
        .map(|p| p.group)
        .collect()
}

pub struct RolloutProbe<'a> {
    group: i32,
    members: &'a [Process],
}

pub struct RolloutObservation {
    processes: Vec<UserProcess>,
    held: HeldRollouts,
    extra_groups: HashMap<i32, HeldRollouts>,
    terminals: Option<Vec<Terminal>>,
}

impl<'a> RolloutProbe<'a> {
    pub(crate) fn for_program(name: &str, group: i32, members: &'a [Process]) -> Option<Self> {
        is_program(name).then_some(Self { group, members })
    }

    pub fn observe(
        &self,
        known_processes: HashSet<(i32, SystemTime)>,
    ) -> Option<RolloutObservation> {
        let processes = codex_processes(known_processes)?;
        let groups = terminal_groups(&processes);
        let held = HeldRollouts::read(&processes, groups, Some(self));
        Some(RolloutObservation {
            processes,
            held,
            extra_groups: HashMap::new(),
            terminals: None,
        })
    }
}

impl RolloutObservation {
    pub fn for_probe(
        &mut self,
        probe: RolloutProbe<'_>,
        is_claimed: impl Fn(&Path) -> bool,
        files: &mut RolloutFiles,
    ) -> (Cow<'_, HeldRollouts>, Option<RolloutSnapshot>) {
        let held = if self.held.covers(&probe) {
            Cow::Borrowed(&self.held)
        } else {
            let read_group = || HeldRollouts::read(&[], HashSet::from([probe.group]), Some(&probe));
            let extra = self
                .extra_groups
                .entry(probe.group)
                .or_insert_with(read_group);
            if !extra.covers(&probe) {
                *extra = read_group();
            }
            let mut combined = self.held.clone();
            combined.replace_group(probe.group, extra);
            Cow::Owned(combined)
        };
        let snapshot = if held.paths.is_empty() {
            None
        } else {
            let terminals = self.terminals.get_or_insert_with(|| {
                self.processes
                    .iter()
                    .filter(|p| p.has_controlling_terminal)
                    .map(Terminal::read)
                    .collect()
            });
            probe.snapshot(terminals, &held, is_claimed, files)
        };
        (held, snapshot)
    }

    pub fn include_claimed_process(&mut self, pid: i32, started_at: SystemTime) {
        if self
            .processes
            .iter()
            .any(|process| process.pid == pid && process.started_at == started_at)
        {
            return;
        }
        let Some(process) = macos_process::process_for_user(pid, unsafe { libc::geteuid() })
            .filter(|process| process.has_controlling_terminal && process.started_at == started_at)
        else {
            return;
        };
        if let Some(extra) = self.extra_groups.remove(&process.group) {
            self.held.replace_group(process.group, &extra);
        }
        if let Some(terminals) = self.terminals.as_mut() {
            terminals.retain(|terminal| terminal.pid != pid);
            terminals.push(Terminal::read(&process));
        }
        self.processes.retain(|process| process.pid != pid);
        self.processes.push(process);
    }
}

impl RolloutProbe<'_> {
    fn snapshot(
        self,
        terminals: &[Terminal],
        held: &HeldRollouts,
        is_claimed: impl Fn(&Path) -> bool,
        files: &mut RolloutFiles,
    ) -> Option<RolloutSnapshot> {
        let direct_count = held
            .paths
            .values()
            .filter(|groups| groups.contains(&self.group))
            .count();
        let mut terminals: Vec<_> = terminals
            .iter()
            .filter(|p| {
                p.group != self.group
                    || self
                        .members
                        .iter()
                        .any(|member| member.pid == p.pid && member.started_at() == p.started_at)
            })
            .cloned()
            .collect();
        let mut members = terminals
            .iter()
            .enumerate()
            .filter(|(_, p)| p.group == self.group);
        let target_index = members
            .clone()
            .find(|(_, p)| p.pid == self.group)
            .or_else(|| members.next().filter(|_| members.next().is_none()))
            .map(|(index, _)| index);
        let target = match target_index {
            Some(index) => terminals.swap_remove(index),
            None if direct_count > 0 => {
                let process =
                    macos_process::process_for_user(self.group, unsafe { libc::geteuid() })?;
                if process.group != self.group {
                    return None;
                }
                Terminal::read(&process)
            }
            None => return None,
        };
        let folders = terminals
            .iter()
            .chain([&target])
            .filter_map(|p| p.folder.as_deref())
            .collect();
        let candidates = held
            .paths
            .iter()
            .filter(|(path, groups)| {
                groups.contains(&self.group) || target.in_sessions(path) || is_claimed(path)
            })
            .filter_map(|(path, groups)| {
                let terminal_holders = groups
                    .intersection(&held.terminal_groups)
                    .copied()
                    .collect();
                Candidate::read(path, terminal_holders, &folders, files)
            })
            .collect();
        Some(RolloutSnapshot {
            target,
            peers: terminals,
            candidates,
            direct_count,
        })
    }
}

fn command_id(args: &[std::ffi::OsString]) -> Option<uuid::Uuid> {
    uuid::Uuid::parse_str(split_resume(args).0?.to_str()?).ok()
}

#[cfg(test)]
mod tests {
    use super::super::{
        Invocation, RestoreLine, resume,
        tests::{Scratch, THREAD_ID, git, managed_worktree_fixture, write_rollout},
    };
    use super::*;
    use std::{
        ffi::{OsStr, OsString},
        fs::File,
        os::unix::process::CommandExt,
        process::{Command, Stdio},
    };

    fn terminal(folder: PathBuf, sessions_dir: PathBuf) -> Terminal {
        Terminal {
            pid: 1,
            group: 1,
            started_at: SystemTime::UNIX_EPOCH,
            session_pid: Some(1),
            folder: Some(folder),
            sessions_dir: Some(sessions_dir),
            command_id: None,
        }
    }

    #[test]
    fn a_non_codex_foreground_does_not_probe_for_a_rollout() {
        assert!(RolloutProbe::for_program("sleep", 1, &[]).is_none());
        assert!(RolloutProbe::for_program("codex", 1, &[]).is_some());
    }

    #[test]
    fn a_rollout_header_is_reused_until_the_file_version_changes() {
        let scratch = Scratch::new();
        let path = scratch.0.join("rollout.jsonl");
        let replacement = scratch.0.join("replacement.jsonl");
        let other_id = THREAD_ID.replace("789ab", "789ac");
        let header = |id| {
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"/work\",\"originator\":\"codex-tui\"}}}}\n"
            )
        };
        fs::write(&path, header(THREAD_ID)).unwrap();
        let mut files = RolloutFiles::default();
        let mut read = || {
            Candidate::read(&path, vec![], &HashSet::new(), &mut files)
                .unwrap()
                .rollout
                .id
                .unwrap()
        };
        assert_eq!(read(), THREAD_ID);
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, header(&other_id)).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(read(), other_id.as_str());

        fs::write(&replacement, header(THREAD_ID)).unwrap();
        File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert_eq!(read(), THREAD_ID);
    }

    #[test]
    fn terminal_group_members_can_hold_rollouts_even_when_they_are_not_named_codex() {
        let scratch = Scratch::new();
        let path = scratch
            .0
            .canonicalize()
            .unwrap()
            .join("rollout-group.jsonl");
        let mut member = Command::new("/bin/cat")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(File::create(&path).unwrap())
            .spawn()
            .unwrap();
        let group = member.id() as i32;
        let held = HeldRollouts::read(&[], HashSet::from([group]), None);
        drop(member.stdin.take());
        assert!(member.wait().unwrap().success());
        assert_eq!(held.paths.get(&path), Some(&HashSet::from([group])));
        assert!(held.complete_shared_paths().unwrap().0.is_empty());
    }

    #[test]
    fn a_shared_file_requires_codex_tui_metadata_in_the_sessions_folder() {
        let scratch = Scratch::new();
        let work = scratch.0.join("work");
        let terminal_alias = scratch.0.join("terminal-alias");
        let meta_alias = scratch.0.join("meta-alias");
        fs::create_dir(&work).unwrap();
        std::os::unix::fs::symlink(&work, &terminal_alias).unwrap();
        std::os::unix::fs::symlink(&work, &meta_alias).unwrap();
        let folder = terminal_folder(&terminal_alias, &["codex".into()]).unwrap();
        let argv = ["codex", "resume", THREAD_ID, "--search"].map(OsString::from);
        let mut terminal = terminal(folder.clone(), scratch.0.clone());
        terminal.command_id = command_id(&argv[1..]);
        let path = scratch.0.join("rollout-a.jsonl");
        let read = |cwd: &Path, originator: &str| {
            let entry = serde_json::json!({
                "type": "session_meta",
                "payload": {"id": THREAD_ID, "cwd": cwd, "originator": originator},
            });
            fs::write(&path, format!("{entry}\n")).unwrap();
            Candidate::read(
                &path,
                vec![],
                &HashSet::from([folder.as_path()]),
                &mut Default::default(),
            )
            .unwrap()
        };
        let candidate = read(&meta_alias, "codex-tui");
        assert!(candidate.matches_session_format(&terminal));
        assert!(candidate.matches_folder(&terminal));
        assert!(candidate.matches_command(&terminal));
        assert_eq!(
            candidate.modified_at,
            fs::metadata(&path).unwrap().modified().unwrap()
        );
        assert!(!read(&scratch.0.join("missing"), "codex-tui").matches_folder(&terminal));
        assert!(!read(Path::new("."), "codex-tui").matches_folder(&terminal));
        assert!(!read(&meta_alias, "codex_exec").matches_session_format(&terminal));
        terminal.sessions_dir = Some(scratch.0.join("sessions"));
        assert!(!candidate.matches_session_format(&terminal));
    }

    #[test]
    fn shared_rollout_matches_only_the_verified_worktree_at_the_same_repository_path() {
        let scratch = Scratch::new();
        let repo = scratch.0.join("repo");
        let checkout = scratch.0.join("worktree");
        let other_repo = scratch.0.join("other");
        git(&scratch.0, &["init", "-q", other_repo.to_str().unwrap()]);
        let owner = managed_worktree_fixture(&repo, &checkout);
        for folder in [
            repo.join("crates/ui"),
            checkout.join("crates/ui"),
            repo.join("crates/other"),
            other_repo.join("crates/ui"),
        ] {
            fs::create_dir_all(folder).unwrap();
        }
        let path = scratch.0.join("rollout-worktree.jsonl");
        write_rollout(&path, &checkout.join("crates/ui"), &[]);
        let read = |folder: &Path| {
            let canonical = folder.canonicalize().unwrap();
            let candidate = Candidate::read(
                &path,
                vec![],
                &HashSet::from([canonical.as_path()]),
                &mut Default::default(),
            )
            .unwrap();
            candidate
                .matches_folder(&terminal(canonical, scratch.0.clone()))
                .then_some(candidate.rollout)
        };
        let folder = repo.join("crates/ui");
        assert!(read(&folder).is_none());
        for record in [
            format!(r#"{{"version":2,"ownerThreadId":"{THREAD_ID}"}}"#),
            r#"{"version":1,"ownerThreadId":""}"#.into(),
            format!(r#"{{"version":1,"owner_thread_id":"{THREAD_ID}"}}"#),
            r#"{"version":1,"ownerThreadId":"unrelated"}"#.into(),
            "invalid JSON".into(),
        ] {
            fs::write(&owner, &record).unwrap();
            assert!(read(&folder).is_none(), "{record}");
        }
        fs::write(
            &owner,
            format!(r#"{{"version":1,"ownerThreadId":"{THREAD_ID}"}}"#),
        )
        .unwrap();
        let selected = read(&folder).unwrap();
        assert_eq!(selected.path, path);
        assert_eq!(selected.id.as_deref(), Some(OsStr::new(THREAD_ID)));
        assert!(read(&repo.join("crates/other")).is_none());
        assert!(read(&other_repo.join("crates/ui")).is_none());
        git(&checkout.join("crates/ui"), &["init", "-q"]);
        assert!(read(&folder).is_some());

        let invocation = Invocation {
            argv: vec!["codex".into()],
            env: vec![],
        };
        let Some(RestoreLine::Continuation(value)) = resume(
            &invocation.argv,
            &invocation,
            &folder,
            Some(&selected),
            &mut Default::default(),
        ) else {
            panic!("expected a Codex continuation")
        };
        assert!(value.submit);
        assert_eq!(value.cwd, folder);
        assert_eq!(
            value.line,
            format!(
                "codex resume {THREAD_ID} -C {}",
                checkout.join("crates/ui").display()
            )
        );
    }
}
