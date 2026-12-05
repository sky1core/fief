use fief_external::codex::{
    Rollout, RolloutHeaderCache, RolloutProbe, TitleRollouts, TitleThreadId,
};
use std::time::SystemTime;

pub(crate) fn select(
    probe: RolloutProbe<'_>,
    title: Option<(&str, SystemTime)>,
    title_rollouts: &mut TitleRollouts,
    headers: &mut RolloutHeaderCache,
) -> Option<Rollout> {
    if let Some((title, written_at)) = title
        && let Some(thread) = TitleThreadId::parse(title)
        && let Some(process @ (_, started_at)) = probe.process_identity()
        && written_at >= started_at
    {
        return title_rollouts.find(probe.codex_home()?, thread, process, headers);
    }
    let [file] = probe.open_rollouts()?.try_into().ok()?;
    file.read(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fief_external::foreground::{self, AgentLookup};
    use std::{
        fs,
        io::{BufRead, BufReader, Write},
        os::unix::process::CommandExt,
        path::PathBuf,
        process::{Command, Stdio},
    };

    const FIXTURE_ENV: &str = "FIEF_CODEX_CLAIMS_FIXTURE";

    struct Scratch(PathBuf);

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

    #[test]
    fn the_latest_direct_conversation_is_unconfirmed_when_both_files_become_shared() {
        const FIRST: &str = "019abcde-f012-7abc-8def-0123456789ab";
        const SECOND: &str = "019abcde-f012-7abc-8def-0123456789ac";
        let dir =
            Scratch(std::env::temp_dir().join(format!("fief-claims-{}", uuid::Uuid::new_v4())));
        fs::create_dir(&dir.0).unwrap();
        for (name, id) in [
            ("rollout-first.jsonl", FIRST),
            ("rollout-second.jsonl", SECOND),
        ] {
            fs::write(
                dir.0.join(name),
                format!(
                    "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"/work\",\"originator\":\"codex-tui\"}}}}\n"
                ),
            )
            .unwrap();
        }
        let day = dir.0.join("sessions/2025/12/01");
        fs::create_dir_all(&day).unwrap();
        fs::copy(
            dir.0.join("rollout-first.jsonl"),
            day.join(format!("rollout-2025-12-01T00-00-00-{FIRST}.jsonl")),
        )
        .unwrap();
        let start = || {
            Command::new(std::env::current_exe().unwrap())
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
                .env("CODEX_HOME", &dir.0)
                .current_dir(&dir.0)
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let mut backend = start();
        let mut tui = start();
        let mut backend_output = BufReader::new(backend.stdout.take().unwrap());
        let mut output = BufReader::new(tui.stdout.take().unwrap());
        let mut input = tui.stdin.take().unwrap();
        let wait_for_files = |output: &mut BufReader<_>| {
            assert!(
                output
                    .lines()
                    .any(|line| line.unwrap().ends_with("files ready"))
            );
        };
        writeln!(
            backend.stdin.as_mut().unwrap(),
            "rollout-first.jsonl rollout-second.jsonl"
        )
        .unwrap();
        wait_for_files(&mut backend_output);
        let mut set_files = |paths| {
            writeln!(input, "{paths}").unwrap();
            wait_for_files(&mut output);
        };
        set_files("");
        let mut cache = foreground::ForegroundCache::default();
        let mut headers = RolloutHeaderCache::default();
        let mut title_rollouts = TitleRollouts::default();
        let mut observe = |title: Option<(&str, SystemTime)>| {
            foreground::probe(
                tui.id() as i32,
                std::process::id() as i32,
                None,
                None,
                None,
                &mut cache,
                Some(AgentLookup {
                    confirm: &mut || true,
                    select_codex: &mut |probe| {
                        select(probe, title, &mut title_rollouts, &mut headers)
                    },
                    codex_cwd: &mut |_| None,
                }),
            )
            .unwrap()
            .conversation
        };
        let shared = observe(None);
        let title = "Codex | 019abcde-f012-7abc-8def-01234...";
        let title_only = observe(Some((title, SystemTime::now())));
        set_files("rollout-first.jsonl rollout-second.jsonl");
        let both = observe(None);
        set_files("rollout-first.jsonl");
        let first = observe(None);
        let missing_title = observe(Some((SECOND, SystemTime::now())));
        set_files("rollout-second.jsonl");
        let second = observe(None);
        let stale_title = observe(Some((title, SystemTime::UNIX_EPOCH)));
        let fresh_title = observe(Some((title, SystemTime::now())));
        set_files("");
        let closed = observe(None);
        drop(input);
        drop(backend.stdin.take());
        assert!(tui.wait().unwrap().success());
        assert!(backend.wait().unwrap().success());
        assert_eq!(shared, None);
        assert_eq!(both, None);
        assert_eq!(missing_title, None);
        for (state, file, id) in [
            ("first file held", first, FIRST),
            ("second file held", second, SECOND),
            ("title only", title_only, FIRST),
            ("stale title", stale_title, SECOND),
            ("fresh title", fresh_title, FIRST),
        ] {
            assert!(
                matches!(&file, Some(fief_external::conversation::ConversationFile::Codex {
                thread_id: Some(id_from_header), ..
            }) if id_from_header == id),
                "{state}: {file:?}"
            );
        }
        assert_eq!(closed, None);
    }
}
