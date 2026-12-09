use fief_external::codex::{
    DefaultTitle, Rollout, RolloutCwd, RolloutHeaderCache, RolloutProbe, SessionIndexVersion,
    ThreadLabels, TitleRolloutLookup, TitleRollouts, TitleThreadId, may_show_project,
    session_index_path,
};
use std::{collections::HashMap, path::PathBuf, time::SystemTime};

type ProcessIdentity = (i32, SystemTime);

#[derive(Default)]
pub(crate) struct CodexClaims {
    title_rollouts: TitleRollouts,
    headers: RolloutHeaderCache,
    names: Option<NameClaims>,
}

struct NameClaims {
    home: PathBuf,
    index_path: PathBuf,
    index: Option<(SessionIndexVersion, ThreadLabels)>,
    candidates: HashMap<String, NameCandidate>,
}

#[derive(Default)]
struct NameCandidate {
    rollouts: TitleRollouts,
    headers: RolloutHeaderCache,
    cwd: RolloutCwd,
    seen: bool,
}

pub(crate) fn select(
    probe: RolloutProbe<'_>,
    title: Option<(&str, SystemTime)>,
    claims: &mut CodexClaims,
) -> Option<Rollout> {
    let fresh = title.and_then(|(title, written_at)| {
        let process = probe.process_identity()?;
        (written_at >= process.1).then_some((title, process))
    });
    if let Some((title, process)) = fresh
        && let Some(thread) = TitleThreadId::parse(title)
    {
        return claims.title_rollouts.find(
            probe.codex_home()?,
            thread,
            process,
            &mut claims.headers,
        );
    }
    let opened: Result<[_; 1], _> = probe.open_rollouts()?.try_into();
    if let Ok([file]) = opened {
        return file.read(&mut claims.headers);
    }
    let Some((title, process)) =
        fresh.and_then(|(title, process)| Some((DefaultTitle::parse(title)?, process)))
    else {
        if let Some(names) = &mut claims.names {
            names.candidates.clear();
        }
        return None;
    };
    let Some(home) = probe.codex_home() else {
        claims.names = None;
        return None;
    };
    if claims.names.as_ref().is_none_or(|names| names.home != home) {
        claims.names = Some(NameClaims {
            index_path: session_index_path(&home),
            home,
            index: None,
            candidates: HashMap::new(),
        });
    }
    claims.names.as_mut()?.find(title, process)
}

impl NameClaims {
    fn find(&mut self, title: DefaultTitle<'_>, process: ProcessIdentity) -> Option<Rollout> {
        let labels = SessionIndexVersion::read(&self.index_path).and_then(|version| {
            if self
                .index
                .as_ref()
                .is_none_or(|(previous, _)| *previous != version)
            {
                self.index = Some((version, version.thread_labels(&self.index_path)?));
            }
            self.index.as_ref().map(|(_, labels)| labels)
        });
        let Some(labels) = labels else {
            self.candidates.clear();
            return None;
        };
        let mut named: Vec<(&String, Vec<&str>)> = Vec::new();
        let mut positions = HashMap::new();
        for (name, project) in title.splits() {
            for id in labels.ids_for(name) {
                let at = *positions.entry(id).or_insert_with(|| {
                    named.push((id, Vec::new()));
                    named.len() - 1
                });
                named[at].1.push(project);
            }
        }
        let mut found = None;
        let mut ambiguous = false;
        for (id, projects) in named {
            let Some(thread) = TitleThreadId::full(id) else {
                continue;
            };
            let candidate = self.candidates.entry(id.clone()).or_default();
            candidate.seen = true;
            match candidate.rollouts.lookup(
                self.home.clone(),
                thread,
                process,
                &mut candidate.headers,
            ) {
                TitleRolloutLookup::Found(rollout) if found.is_none() => {
                    let shown = candidate.cwd.read(&rollout).is_some_and(|cwd| {
                        projects
                            .iter()
                            .any(|project| may_show_project(cwd, project))
                    });
                    found = Some((rollout, shown));
                }
                TitleRolloutLookup::Absent => {}
                TitleRolloutLookup::Found(_) | TitleRolloutLookup::Unconfirmed => {
                    ambiguous = true;
                    break;
                }
            }
        }
        self.candidates
            .retain(|_, candidate| std::mem::take(&mut candidate.seen));
        match found {
            Some((rollout, true)) if !ambiguous => Some(rollout),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fief_external::{
        conversation::ConversationFile,
        foreground::{self, AgentLookup, Foreground},
    };
    use std::{
        fs,
        io::{BufRead, BufReader, Write},
        os::unix::{fs::PermissionsExt, process::CommandExt},
        path::Path,
        process::{Child, ChildStdout, Command, Stdio},
    };

    const FIXTURE_ENV: &str = "FIEF_CODEX_CLAIMS_FIXTURE";
    const FIRST: &str = "019abcde-f012-7abc-8def-0123456789ab";
    const SECOND: &str = "019abcde-f012-7abc-8def-0123456789ac";

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("fief-claims-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn name_thread(&self, id: &str, label: &str) {
            let mut index = fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(session_index_path(&self.0))
                .unwrap();
            writeln!(
                index,
                "{{\"id\":\"{id}\",\"thread_name\":\"{label}\",\"updated_at\":\"unknown\"}}"
            )
            .unwrap();
        }

        fn session_path(&self, id: &str) -> PathBuf {
            let day = self.0.join("sessions/2025/12/01");
            fs::create_dir_all(&day).unwrap();
            day.join(format!("rollout-2025-12-01T00-00-00-{id}.jsonl"))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    #[ignore = "Codex process fixture for the rollout claim test"]
    fn codex_fixture() {
        if std::env::var_os(FIXTURE_ENV).is_none() {
            return;
        }
        let mut held = Vec::new();
        for paths in std::io::stdin().lines() {
            held.clear();
            for path in paths.unwrap().split_whitespace() {
                held.push(fs::File::open(path).unwrap());
            }
            println!("files ready");
        }
    }

    struct CodexFixture {
        child: Child,
        output: BufReader<ChildStdout>,
        foreground: foreground::ForegroundCache,
        claims: CodexClaims,
    }

    impl CodexFixture {
        fn start(home: &Path) -> Self {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .arg0("codex")
                .args([
                    "codex_claims::tests::codex_fixture",
                    "--exact",
                    "--ignored",
                    "--nocapture",
                    "--quiet",
                ])
                .env_clear()
                .env(FIXTURE_ENV, "1")
                .env("CODEX_HOME", home)
                .current_dir(home)
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let output = BufReader::new(child.stdout.take().unwrap());
            let mut fixture = Self {
                child,
                output,
                foreground: Default::default(),
                claims: Default::default(),
            };
            fixture.hold_files("");
            fixture
        }

        fn hold_files(&mut self, paths: &str) {
            writeln!(self.child.stdin.as_mut().unwrap(), "{paths}").unwrap();
            assert!(
                (&mut self.output)
                    .lines()
                    .any(|line| line.unwrap().ends_with("files ready"))
            );
        }

        fn observe(&mut self, title: Option<(&str, SystemTime)>) -> Foreground {
            foreground::probe(
                self.child.id() as i32,
                std::process::id() as i32,
                None,
                None,
                None,
                &mut self.foreground,
                Some(AgentLookup {
                    confirm: &mut || true,
                    select_codex: &mut |probe| select(probe, title, &mut self.claims),
                    codex_cwd: &mut |_| None,
                }),
            )
            .unwrap()
        }

        fn assert_name(&mut self, title: &str, expected: Option<&str>) {
            let observation = self.observe(Some((title, SystemTime::now())));
            assert_eq!(thread_id(&observation.conversation), expected, "{title}");
        }
    }

    impl Drop for CodexFixture {
        fn drop(&mut self) {
            drop(self.child.stdin.take());
            let outcome = self.child.wait().unwrap();
            if !std::thread::panicking() {
                assert!(outcome.success());
            }
        }
    }

    fn thread_id(file: &Option<ConversationFile>) -> Option<&str> {
        let Some(ConversationFile::Codex { thread_id, .. }) = file else {
            return None;
        };
        thread_id.as_deref()?.to_str()
    }

    fn write_rollout(path: &Path, id: &str, cwd: &Path) {
        fs::write(
            path,
            format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"{}\",\"originator\":\"codex-tui\"}}}}\n", cwd.display()),
        )
        .unwrap();
    }

    #[test]
    fn the_latest_direct_conversation_is_unconfirmed_when_both_files_become_shared() {
        let dir = Scratch::new();
        for (name, id) in [
            ("rollout-first.jsonl", FIRST),
            ("rollout-second.jsonl", SECOND),
        ] {
            write_rollout(&dir.0.join(name), id, Path::new("/work"));
        }
        fs::copy(dir.0.join("rollout-first.jsonl"), dir.session_path(FIRST)).unwrap();
        dir.name_thread(FIRST, "Reply OK");
        let mut backend = CodexFixture::start(&dir.0);
        let mut tui = CodexFixture::start(&dir.0);
        backend.hold_files("rollout-first.jsonl rollout-second.jsonl");
        assert_eq!(tui.observe(None).conversation, None);
        let title = "Codex | 019abcde-f012-7abc-8def-01234...";
        tui.assert_name(title, Some(FIRST));
        tui.assert_name("⠼ Reply OK | work", Some(FIRST));
        tui.hold_files("rollout-first.jsonl rollout-second.jsonl");
        assert_eq!(tui.observe(None).conversation, None);
        tui.hold_files("rollout-first.jsonl");
        assert_eq!(thread_id(&tui.observe(None).conversation), Some(FIRST));
        tui.assert_name(SECOND, None);
        tui.hold_files("rollout-second.jsonl");
        assert_eq!(thread_id(&tui.observe(None).conversation), Some(SECOND));
        tui.assert_name("Reply OK | work", Some(SECOND));
        let stale_title = tui.observe(Some((title, SystemTime::UNIX_EPOCH)));
        assert_eq!(thread_id(&stale_title.conversation), Some(SECOND));
        tui.assert_name(title, Some(FIRST));
        tui.hold_files("");
        assert_eq!(tui.observe(None).conversation, None);
    }

    #[test]
    fn a_fresh_name_needs_exactly_one_matching_rollout_and_project() {
        let home = Scratch::new();
        let worktree = home.0.join("linked-worktree");
        let cwd = worktree.join("src");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(
            worktree.join(".git"),
            "gitdir: ../main/.git/worktrees/linked-worktree\n",
        )
        .unwrap();
        let first = home.session_path(FIRST);
        let second = home.session_path(SECOND);
        write_rollout(&first, FIRST, Path::new("/work"));
        write_rollout(&second, SECOND, &cwd);
        home.name_thread(FIRST, "Reply OK");
        home.name_thread(SECOND, "Other");
        let mut tui = CodexFixture::start(&home.0);
        let stale = tui.observe(Some(("Reply OK | work", SystemTime::UNIX_EPOCH)));
        assert_eq!(stale.conversation, None);
        let before = tui.observe(Some(("Reply OK | work", SystemTime::now())));
        assert_eq!(thread_id(&before.conversation), Some(FIRST));
        writeln!(fs::OpenOptions::new().append(true).open(&first).unwrap()).unwrap();
        let after = tui.observe(Some(("⠋ Reply OK | work", SystemTime::now())));
        assert_eq!(thread_id(&after.conversation), Some(FIRST));
        assert!(after.conversation_version.is_some());
        assert!(after.conversation_version != before.conversation_version);
        tui.assert_name("Reply OK | src", None);
        tui.assert_name("Other | linked-worktree", Some(SECOND));
        tui.assert_name("Other | src", Some(SECOND));
        tui.assert_name("Other | work", None);
        tui.assert_name(&format!("{FIRST} | Other | src"), Some(FIRST));

        home.name_thread(SECOND, "Reply OK");
        tui.assert_name("Reply OK | work", None);
        tui.assert_name("Reply OK | src", None);

        home.name_thread(SECOND, "Renamed");
        tui.assert_name("Reply OK | work", Some(FIRST));
        write_rollout(&second, FIRST, Path::new("/work"));
        tui.assert_name("Renamed | work", None);
        write_rollout(&second, SECOND, Path::new("/work"));
        tui.assert_name("Renamed | work", Some(SECOND));
        home.name_thread(FIRST, "Other name");
        tui.assert_name("Reply OK | work", None);

        home.name_thread(FIRST, "⠼ Renamed");
        tui.assert_name("⠙ Renamed | work", Some(SECOND));
        tui.assert_name("⠼ Renamed | work", None);
        tui.assert_name("● ⠋ Renamed | work", Some(SECOND));

        let index_path = session_index_path(&home.0);
        let index = fs::read_to_string(&index_path).unwrap();
        fs::write(&index_path, index.replace("⠼ Renamed", "⠼ Changed")).unwrap();
        fs::File::open(&index_path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        tui.assert_name("⠼ Renamed | work", Some(SECOND));
    }

    #[test]
    fn an_unreadable_same_name_rollout_blocks_confirmation_until_removed() {
        let home = Scratch::new();
        let cwd = home.0.join("proj");
        write_rollout(&home.session_path(FIRST), FIRST, &cwd);
        let second = home.session_path(SECOND);
        fs::write(&second, "invalid header\n").unwrap();
        home.name_thread(FIRST, "Task");
        home.name_thread(SECOND, "Task");
        let mut tui = CodexFixture::start(&home.0);
        tui.assert_name("Task | proj", None);

        fs::rename(second, home.0.join("archived.jsonl")).unwrap();
        tui.assert_name("Task | proj", Some(FIRST));
    }

    #[test]
    fn a_thread_name_with_the_action_required_prefix_can_be_ambiguous() {
        let home = Scratch::new();
        let cwd = home.0.join("proj");
        write_rollout(&home.session_path(FIRST), FIRST, &cwd);
        write_rollout(&home.session_path(SECOND), SECOND, &cwd);
        home.name_thread(FIRST, "Task");
        home.name_thread(SECOND, "[ ! ] Action Required | Task");
        let mut tui = CodexFixture::start(&home.0);
        tui.assert_name("[ ! ] Action Required | Task | proj", None);
        tui.assert_name("Task | proj", Some(FIRST));
    }

    #[test]
    fn a_name_that_is_only_the_action_required_prefix_stays_a_candidate() {
        let home = Scratch::new();
        let cwd = home.0.join("proj");
        write_rollout(&home.session_path(FIRST), FIRST, &cwd);
        write_rollout(&home.session_path(SECOND), SECOND, &cwd);
        home.name_thread(FIRST, "[ ! ] Action Required");
        home.name_thread(SECOND, "[ ! ] Action Required | [ ! ] Action Required");
        let mut tui = CodexFixture::start(&home.0);
        tui.assert_name("[ ! ] Action Required | [ ! ] Action Required | proj", None);
    }

    #[test]
    fn a_name_like_the_action_required_prefix_is_matched_as_written() {
        let home = Scratch::new();
        write_rollout(
            &home.session_path(FIRST),
            FIRST,
            &home.0.join("Task | proj"),
        );
        write_rollout(&home.session_path(SECOND), SECOND, &home.0.join("proj"));
        home.name_thread(FIRST, "[ ! ] Action Required");
        home.name_thread(SECOND, "Task");
        let mut tui = CodexFixture::start(&home.0);
        tui.assert_name("[ ! ] Action Required | Task | proj", None);
        tui.assert_name("[ . ] Action Required | Task | proj", Some(SECOND));
    }

    #[test]
    fn same_name_threads_are_not_told_apart_by_project() {
        let home = Scratch::new();
        write_rollout(
            &home.session_path(FIRST),
            FIRST,
            &home.0.join("work/repo/sub"),
        );
        write_rollout(
            &home.session_path(SECOND),
            SECOND,
            &home.0.join("other/repo"),
        );
        home.name_thread(FIRST, "Task");
        home.name_thread(SECOND, "Task");
        let mut tui = CodexFixture::start(&home.0);
        tui.assert_name("Task | sub", None);
        tui.assert_name("Task | other", None);

        home.name_thread(SECOND, "Other");
        tui.assert_name("Task | sub", Some(FIRST));
        tui.assert_name("Task | repo", Some(FIRST));
        tui.assert_name("Task | work", Some(FIRST));
        tui.assert_name("Task | other", None);
    }

    #[test]
    fn cut_empty_and_cloud_names_count_every_thread_codex_can_show() {
        let home = Scratch::new();
        let cwd = home.0.join("proj");
        write_rollout(&home.session_path(FIRST), FIRST, &cwd);
        write_rollout(&home.session_path(SECOND), SECOND, &cwd);
        let cut = "a".repeat(40);
        home.name_thread(FIRST, &"a".repeat(60));
        home.name_thread(SECOND, &format!("{cut}..."));
        let mut tui = CodexFixture::start(&home.0);
        let cut_title = format!("{cut}... | proj");
        tui.assert_name(&cut_title, None);
        home.name_thread(SECOND, "Other");
        tui.assert_name(&cut_title, Some(FIRST));

        home.name_thread(FIRST, "\u{200B}");
        home.name_thread(SECOND, "⠋");
        tui.assert_name("⠋ | proj", None);
        tui.assert_name("| proj", Some(FIRST));
        home.name_thread(FIRST, "Other");
        tui.assert_name("⠋ | proj", Some(SECOND));

        home.name_thread(FIRST, "☁\u{FE0F} 작업");
        tui.assert_name("☁\u{FE0F} 작업 | proj", Some(FIRST));
    }

    #[test]
    fn empty_projects_count_every_thread() {
        let home = Scratch::new();
        write_rollout(&home.session_path(FIRST), FIRST, &home.0.join("\u{200B}"));
        write_rollout(&home.session_path(SECOND), SECOND, &home.0.join("proj |"));
        home.name_thread(FIRST, "Task | proj");
        home.name_thread(SECOND, "Task");
        let mut tui = CodexFixture::start(&home.0);
        tui.assert_name("Task | proj |", None);
        home.name_thread(SECOND, "Other");
        tui.assert_name("Task | proj |", Some(FIRST));
    }

    #[test]
    fn an_action_required_title_needs_a_name_after_the_prefix() {
        let home = Scratch::new();
        write_rollout(&home.session_path(FIRST), FIRST, &home.0.join("proj"));
        home.name_thread(FIRST, "Action Required");
        let mut tui = CodexFixture::start(&home.0);
        tui.assert_name("[ ! ] Action Required | proj", None);
        tui.assert_name(
            "[ ! ] Action Required | Action Required | proj",
            Some(FIRST),
        );
        tui.assert_name(
            "[ . ] Action Required | Action Required | proj",
            Some(FIRST),
        );
        tui.assert_name(
            "● [ ! ] Action Required | Action Required | proj",
            Some(FIRST),
        );
        tui.assert_name(
            "● [ . ] Action Required | Action Required | proj",
            Some(FIRST),
        );
    }

    #[test]
    fn a_second_rollout_can_make_an_unchanged_title_ambiguous() {
        let home = Scratch::new();
        let date = Command::new("/bin/date")
            .args(["-u", "+%Y/%m/%d"])
            .output()
            .unwrap();
        assert!(date.status.success());
        let date = std::str::from_utf8(&date.stdout).unwrap().trim_end();
        let day = home.0.join("sessions").join(date);
        fs::create_dir_all(&day).unwrap();
        let second = day.join(format!(
            "rollout-{}T00-00-00-{SECOND}.jsonl",
            date.replace('/', "-")
        ));
        fs::File::open(day)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let cwd = home.0.join("proj");
        write_rollout(&home.session_path(FIRST), FIRST, &cwd);
        home.name_thread(FIRST, "Task");
        home.name_thread(SECOND, "Task");

        let mut tui = CodexFixture::start(&home.0);
        tui.assert_name("Task | proj", Some(FIRST));
        write_rollout(&second, SECOND, &cwd);
        tui.assert_name("Task | proj", None);
    }

    #[test]
    fn a_long_turn_keeps_its_recorded_project_name() {
        let home = Scratch::new();
        let path = home.session_path(FIRST);
        write_rollout(&path, FIRST, &home.0.join("initial"));
        home.name_thread(FIRST, "Task");
        let cwd = home.0.join("proj");
        let mut rollout = fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(
            rollout,
            "{{\"type\":\"turn_context\",\"payload\":{{\"cwd\":{cwd:?}}}}}"
        )
        .unwrap();
        let filler = format!(
            "{{\"type\":\"response_item\",\"payload\":\"{}\"}}\n",
            "x".repeat(8192)
        );
        rollout.write_all(filler.repeat(129).as_bytes()).unwrap();

        let mut tui = CodexFixture::start(&home.0);
        tui.assert_name("Task | proj", Some(FIRST));
    }

    #[test]
    fn the_latest_recorded_cwd_supplies_the_project_name() {
        let home = Scratch::new();
        let path = home.session_path(FIRST);
        write_rollout(&path, FIRST, &home.0.join("X"));
        home.name_thread(FIRST, "Task");
        let mut tui = CodexFixture::start(&home.0);
        tui.assert_name("Task | X", Some(FIRST));

        let cwd = home.0.join("Y");
        let mut rollout = fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(rollout, "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"thread_settings_applied\",\"thread_settings\":{{\"cwd\":{cwd:?}}}}}}}").unwrap();
        tui.assert_name("Task | X", None);
        tui.assert_name("Task | Y", Some(FIRST));

        writeln!(
            rollout,
            r#"{{"type":"turn_context","payload":{{"cwd":"relative"}}}}"#
        )
        .unwrap();
        tui.assert_name("Task | Y", None);
    }

    #[test]
    fn the_project_name_can_contain_a_separator() {
        let home = Scratch::new();
        write_rollout(&home.session_path(FIRST), FIRST, &home.0.join("repo | cli"));
        home.name_thread(FIRST, "Task");
        let mut tui = CodexFixture::start(&home.0);
        tui.assert_name("Task | repo | cli", Some(FIRST));

        write_rollout(&home.session_path(SECOND), SECOND, &home.0.join("cli"));
        home.name_thread(SECOND, "Task | repo");
        tui.assert_name("Task | repo | cli", None);
    }

    #[test]
    fn an_unreadable_index_is_retried_even_when_its_version_stays_the_same() {
        let home = Scratch::new();
        write_rollout(&home.session_path(FIRST), FIRST, &home.0.join("proj"));
        home.name_thread(FIRST, "Task");
        let path = session_index_path(&home.0);
        let file = fs::File::open(&path).unwrap();
        let metadata = file.metadata().unwrap();
        file.set_permissions(fs::Permissions::from_mode(0o000))
            .unwrap();

        let mut tui = CodexFixture::start(&home.0);
        let unreadable = tui.observe(Some(("Task | proj", SystemTime::now())));
        file.set_permissions(metadata.permissions()).unwrap();
        let restored = fs::metadata(path).unwrap();
        assert_eq!(metadata.len(), restored.len());
        assert_eq!(metadata.modified().unwrap(), restored.modified().unwrap());
        assert_eq!(thread_id(&unreadable.conversation), None);
        tui.assert_name("Task | proj", Some(FIRST));
    }
}
