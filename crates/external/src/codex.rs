use crate::conversation::valid_label;
use crate::timestamp::parse_rfc3339_unix_ms;
#[cfg(target_os = "macos")]
use crate::{
    cli_options::{Takes, conversation_id, listed, option_groups},
    conversation::{
        FileVersion, MAX_TRANSCRIPT_BYTES, ParsedFile, complete_lines, read_transcript_tail,
    },
    foreground::RestoreLine,
    git::{read_git_layout, read_metadata, read_worktree_layout},
    macos_process::Invocation,
    unix_command::{env_prefix, path_lookup, spaced, typed_word, typed_words},
};
use fief_core::protocol::AgentStatus;
use serde::Deserialize;
#[cfg(target_os = "macos")]
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

#[cfg(target_os = "macos")]
mod shared;
#[cfg(target_os = "macos")]
pub use shared::{
    Candidate, HeldRollouts, RolloutFiles, RolloutObservation, RolloutProbe, RolloutSnapshot,
    Terminal,
};

pub(crate) fn is_program(name: &str) -> bool {
    name == "codex"
}

#[cfg(target_os = "macos")]
const MANAGED_PACKAGE_ROOT: &str = "CODEX_MANAGED_PACKAGE_ROOT";

#[cfg(target_os = "macos")]
const CODEX_VALUE: [&str; 18] = [
    "-c",
    "--config",
    "--enable",
    "--disable",
    "--remote",
    "--remote-auth-token-env",
    "-m",
    "--model",
    "--local-provider",
    "-p",
    "--profile",
    "-s",
    "--sandbox",
    "-C",
    "--cd",
    "--add-dir",
    "-a",
    "--ask-for-approval",
];

#[cfg(target_os = "macos")]
pub(crate) fn launched_name(invocation: &Invocation) -> Option<OsString> {
    let argv = &invocation.argv;
    let package = invocation.var(MANAGED_PACKAGE_ROOT)?;
    let program = Path::new(&argv[0]);
    let name = program.file_name()?;
    (program.is_absolute()
        && fs::canonicalize(path_lookup(invocation.var("PATH")?, name)?)
            .ok()?
            .starts_with(package))
    .then(|| name.to_owned())
}

#[cfg(target_os = "macos")]
pub(crate) fn resume(
    argv: &[OsString],
    invocation: &Invocation,
    cwd: &Path,
    rollout: Option<&Rollout>,
    folders: &mut ParsedFile<Option<PathBuf>>,
) -> Option<RestoreLine> {
    let prefix = env_prefix(invocation, "CODEX_HOME")?;
    let conversation = rollout.and_then(|rollout| {
        let id = rollout.id.as_ref().filter(|id| conversation_id(id))?;
        Some((rollout, id))
    });
    let id = conversation.map(|(_, id)| id);
    let folder = conversation.and_then(|(rollout, _)| {
        let (_, folder) = folders.read(&rollout.path, parse_conversation_cwd)?;
        let folder = folder.as_ref()?.clone();
        let canonical = folder.canonicalize().ok()?;
        canonical.is_dir().then_some((folder, canonical))
    });
    let arguments = codex_resume_arguments(&argv[1..], id, folder.is_some());
    let (arguments, submit) = match (arguments, id) {
        (Some(arguments), _) => (arguments, true),
        (None, Some(id)) => (vec![id], false),
        (None, None) => {
            let typed = typed_words(argv.iter())?;
            return Some(RestoreLine::arguments(
                format!("{prefix}{}", typed.join(" ")),
                cwd,
            ));
        }
    };
    let mut words = typed_words(arguments.into_iter())?;
    if let Some((folder, canonical)) = folder
        && cwd.canonicalize().is_ok_and(|cwd| cwd != canonical)
    {
        words.push("-C".into());
        words.push(typed_word(folder.as_os_str())?);
    }
    Some(RestoreLine::continuation(
        format!("{prefix}{} resume{}", typed_word(&argv[0])?, spaced(words)),
        submit,
        cwd,
    ))
}

#[cfg(target_os = "macos")]
pub(crate) fn codex_resume_arguments<'a>(
    args: &'a [OsString],
    id: Option<&'a OsString>,
    replace_cd: bool,
) -> Option<Vec<&'a OsString>> {
    let (conversation, options) = split_resume(args);
    let groups = option_groups(options, |name| {
        if listed(&CODEX_VALUE, name) {
            Takes::Value
        } else {
            Takes::Nothing
        }
    })?;
    Some(
        id.or(conversation)
            .into_iter()
            .chain(
                groups
                    .into_iter()
                    .filter(|group| {
                        let word = group[0].as_bytes();
                        !matches!(word, b"--last" | b"--worktree")
                            && (!replace_cd
                                || (!matches!(word, b"-C" | b"--cd")
                                    && inline_cd_value(word).is_none()))
                    })
                    .flatten(),
            )
            .collect(),
    )
}

#[cfg(target_os = "macos")]
fn split_resume(args: &[OsString]) -> (Option<&OsString>, &[OsString]) {
    match args.split_first() {
        Some((first, rest)) if first == "resume" => match rest.split_first() {
            Some((id, options)) if conversation_id(id) => (Some(id), options),
            _ => (None, rest),
        },
        _ => (None, args),
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone)]
pub struct Rollout {
    pub path: PathBuf,
    pub id: Option<OsString>,
}

#[cfg(target_os = "macos")]
fn is_rollout(path: &Path) -> bool {
    path.file_name()
        .map(OsStr::as_bytes)
        .is_some_and(|name| name.starts_with(b"rollout-") && name.ends_with(b".jsonl"))
}

#[cfg(target_os = "macos")]
fn inline_cd_value(arg: &[u8]) -> Option<&[u8]> {
    arg.strip_prefix(b"--cd=").or_else(|| {
        let value = arg.strip_prefix(b"-C")?;
        (!value.is_empty()).then(|| value.strip_prefix(b"=").unwrap_or(value))
    })
}

#[cfg(target_os = "macos")]
fn terminal_folder(cwd: &Path, argv: &[OsString]) -> Option<PathBuf> {
    let mut args = argv.iter().skip(1).take_while(|arg| *arg != "--");
    let mut folder = None;
    while let Some(arg) = args.next() {
        let arg = arg.as_bytes();
        if matches!(arg, b"-C" | b"--cd") {
            folder = Some(args.next()?.as_os_str());
        } else if let Some(value) = inline_cd_value(arg) {
            folder = Some(OsStr::from_bytes(value));
        }
    }
    match folder {
        Some(folder) if !folder.is_empty() => fs::canonicalize(cwd.join(folder)).ok(),
        Some(_) => None,
        None => fs::canonicalize(cwd).ok(),
    }
}

#[cfg(target_os = "macos")]
fn verify_linked_worktree(cwd: &Path, id: &str, folder: &Path) -> Option<()> {
    let worktree = read_worktree_layout(cwd)?;
    let common = worktree.common_dir.as_deref()?;
    let terminal = read_git_layout(folder)?;
    let terminal_common = terminal
        .common_dir
        .as_deref()
        .unwrap_or(&terminal.git_dir)
        .canonicalize()
        .ok()?;
    if common != terminal_common
        || cwd.strip_prefix(worktree.root).ok()? != folder.strip_prefix(terminal.root).ok()?
    {
        return None;
    }
    let owner = read_metadata(&worktree.git_dir.join("codex-thread.json"))?;
    (worktree_owner(&owner)? == id).then_some(())
}

#[cfg(target_os = "macos")]
fn worktree_owner(bytes: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Owner {
        version: u8,
        owner_thread_id: String,
    }
    let owner: Owner = serde_json::from_slice(bytes).ok()?;
    (owner.version == 1 && !owner.owner_thread_id.is_empty()).then_some(owner.owner_thread_id)
}

#[cfg(target_os = "macos")]
const SESSION_META_LIMIT: u64 = 1024 * 1024;

#[cfg(target_os = "macos")]
#[derive(Deserialize)]
struct SessionMeta {
    id: String,
    cwd: PathBuf,
    originator: String,
}

#[cfg(target_os = "macos")]
fn read_session_meta(reader: impl Read) -> io::Result<Option<SessionMeta>> {
    let mut line = Vec::new();
    BufReader::new(reader.take(SESSION_META_LIMIT)).read_until(b'\n', &mut line)?;
    Ok(line.strip_suffix(b"\n").and_then(parse_session_meta_line))
}

#[cfg(target_os = "macos")]
fn parse_session_meta_line(line: &[u8]) -> Option<SessionMeta> {
    #[derive(Deserialize)]
    struct Entry {
        #[serde(rename = "type")]
        _kind: Kind,
        payload: SessionMeta,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Kind {
        SessionMeta,
    }

    let entry: Entry = serde_json::from_slice(line).ok()?;
    Some(entry.payload)
}

#[cfg(target_os = "macos")]
fn parse_conversation_cwd(file: &mut File, version: FileVersion) -> Option<Option<PathBuf>> {
    let (bytes, starts_on_line) = read_transcript_tail(file, version.length)?;
    if let Some(cwd) = complete_lines(&bytes, starts_on_line)
        .rev()
        .find_map(parse_cwd_update)
    {
        return Some(cwd);
    }
    if version.length > MAX_TRANSCRIPT_BYTES {
        return Some(None);
    }
    Some(
        complete_lines(&bytes, true)
            .next()
            .and_then(parse_session_meta_line)
            .map(|meta| meta.cwd)
            .filter(|cwd| cwd.is_absolute()),
    )
}

#[cfg(target_os = "macos")]
fn parse_cwd_update(line: &[u8]) -> Option<Option<PathBuf>> {
    use serde_json::Value;

    #[derive(Deserialize)]
    struct Record {
        #[serde(rename = "type")]
        kind: Kind,
        #[serde(default)]
        payload: Value,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Kind {
        TurnContext,
        EventMsg,
    }
    let record: Record = serde_json::from_slice(line).ok()?;
    let payload = match record.kind {
        Kind::TurnContext => &record.payload,
        Kind::EventMsg if record.payload["type"] == "thread_settings_applied" => {
            &record.payload["thread_settings"]
        }
        Kind::EventMsg => return None,
    };
    Some(
        payload["cwd"]
            .as_str()
            .map(PathBuf::from)
            .filter(|cwd| cwd.is_absolute()),
    )
}

pub(crate) fn parse_codex(
    lines: impl DoubleEndedIterator<Item = impl AsRef<[u8]>>,
    thread_id: Option<&str>,
    status: &mut AgentStatus,
) {
    #[derive(Deserialize)]
    struct Line {
        #[serde(rename = "type")]
        kind: Kind,
        payload: Payload,
        #[serde(default)]
        timestamp: serde_json::Value,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Kind {
        TurnContext,
        EventMsg,
        TokenUsageRecord,
    }

    #[derive(Deserialize)]
    struct Payload {
        thread_id: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        #[serde(rename = "type")]
        kind: Option<EventKind>,
        info: Option<Context>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum EventKind {
        TokenCount,
    }

    #[derive(Deserialize)]
    struct Context {
        last_token_usage: Option<Usage>,
        model_context_window: Option<u64>,
    }

    #[derive(Deserialize)]
    struct Usage {
        total_tokens: Option<u64>,
    }

    let (mut turn_found, mut context_found, mut response_found) = (false, false, false);
    status.last_response_unix_ms = None;
    for line in lines.rev() {
        match serde_json::from_slice(line.as_ref()) {
            Ok(Line {
                kind: Kind::TurnContext,
                payload,
                ..
            }) if !turn_found => {
                status.model = valid_label(payload.model);
                status.effort = valid_label(payload.effort);
                turn_found = true;
            }
            Ok(Line {
                kind: Kind::EventMsg,
                payload:
                    Payload {
                        kind: Some(EventKind::TokenCount),
                        info: Some(info),
                        ..
                    },
                ..
            }) if !context_found => {
                status.context_tokens = info.last_token_usage.and_then(|usage| usage.total_tokens);
                status.context_window = info.model_context_window;
                context_found = true;
            }
            Ok(Line {
                kind: Kind::TokenUsageRecord,
                payload,
                timestamp,
            }) if !response_found
                && thread_id.is_some_and(|id| payload.thread_id.as_deref() == Some(id)) =>
            {
                status.last_response_unix_ms = timestamp.as_str().and_then(parse_rfc3339_unix_ms);
                response_found = true;
            }
            _ => {}
        }
        if turn_found && context_found && response_found {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::complete_lines;
    #[cfg(target_os = "macos")]
    use std::fs::OpenOptions;

    const CODEX_TURN: &str = r#"{"timestamp":"2025-01-01T00:01:00Z","type":"turn_context","payload":{"model":"gpt-6.2-sol","effort":"high"}}"#;
    const CODEX_USAGE: &str = concat!(
        r#"{"timestamp":"2025-01-01T00:00:00.123Z","type":"token_usage_record","payload":{"#,
        r#""thread_id":"019abcde-f012-7abc-8def-0123456789ab","session_id":"019abcde-f012-7abc-8def-0123456789ac","#,
        r#""turn_id":"turn_1","root_turn_id":"turn_1","response_id":"resp_1","#,
        r#""usage":{"input_tokens":180343,"cached_input_tokens":179968,"output_tokens":250,"reasoning_output_tokens":0,"total_tokens":180593},"#,
        r#""turn_token_usage":{"input_tokens":180343,"cached_input_tokens":179968,"output_tokens":250,"reasoning_output_tokens":0,"total_tokens":180593},"#,
        r#""thread_token_usage":{"input_tokens":180343,"cached_input_tokens":179968,"output_tokens":250,"reasoning_output_tokens":0,"total_tokens":180593}}}"#,
    );
    const CODEX_CONTEXT: &str = r#"{"timestamp":"2025-01-01T00:00:00.456Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":180343,"cached_input_tokens":179968,"output_tokens":250,"total_tokens":180593},"model_context_window":475000}}}"#;
    const CODEX_NULL: &str = r#"{"timestamp":"2025-01-01T00:02:00Z","type":"event_msg","payload":{"type":"token_count","info":null}}"#;

    pub(super) const THREAD_ID: &str = "019abcde-f012-7abc-8def-0123456789ab";
    const FORK_THREAD_ID: &str = "019abcde-f012-7abc-8def-0123456789bb";

    #[cfg(target_os = "macos")]
    #[test]
    fn session_meta_requires_a_complete_first_line_within_the_limit() {
        let line = format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{THREAD_ID}\",\"cwd\":\"/work\",\"originator\":\"codex-tui\",\"base_instructions\":\"{}\"}}}}",
            "a".repeat(48 * 1024)
        );
        let input = format!("{line}\ninvalid later line\n");
        let meta = read_session_meta(input.as_bytes()).unwrap().unwrap();
        assert_eq!(meta.id, THREAD_ID);
        assert_eq!(meta.cwd, Path::new("/work"));
        assert_eq!(meta.originator, "codex-tui");

        let oversized = format!("{line}{}\n", " ".repeat(SESSION_META_LIMIT as usize));
        for invalid in [
            line.clone(),
            format!("broken\n{line}\n"),
            format!("{CODEX_TURN}\n{line}\n"),
            oversized,
        ] {
            assert!(read_session_meta(invalid.as_bytes()).unwrap().is_none());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn terminal_folder_resolves_cd_arguments() {
        let cwd = fs::canonicalize(std::env::temp_dir()).unwrap();
        let parent = cwd.parent().unwrap();
        let absolute = parent.to_str().unwrap();
        for (args, expected) in [
            (vec!["resume"], cwd.as_path()),
            (vec!["-C", ".."], parent),
            (vec!["-C.."], parent),
            (vec!["-C=.."], parent),
            (vec!["--cd", absolute], parent),
            (vec!["--cd=.."], parent),
            (vec!["-C..", "--cd=."], cwd.as_path()),
            (vec!["-C..", "--", "--cd=."], parent),
        ] {
            let argv: Vec<_> = ["-C.."]
                .into_iter()
                .chain(args)
                .map(OsString::from)
                .collect();
            assert_eq!(
                terminal_folder(&cwd, &argv).as_deref(),
                Some(expected),
                "{argv:?}"
            );
        }
        let missing = format!("--cd={}", uuid::Uuid::new_v4());
        let argv = [OsString::from("codex"), OsString::from(missing)];
        assert!(terminal_folder(&cwd, &argv).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn worktree_owner_requires_a_nonempty_thread_id() {
        assert!(worktree_owner(br#"{"version":1,"ownerThreadId":""}"#).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resume_uses_the_latest_recorded_folder_and_replaces_typed_cd_options() {
        let scratch = Scratch::new();
        let path = scratch.0.join("rollout-worktree.jsonl");
        let start = scratch.0.join("main");
        let turn = scratch.0.join("turn folder");
        let settings = scratch.0.join("settings folder");
        let alias = scratch.0.join("alias");
        fs::create_dir(&start).unwrap();
        fs::create_dir(&turn).unwrap();
        fs::create_dir(&settings).unwrap();
        std::os::unix::fs::symlink(&settings, &alias).unwrap();

        let records = [
            serde_json::json!({
                "timestamp": "2025-01-02",
                "type": "turn_context",
                "payload": {"cwd": turn},
            }),
            serde_json::json!({
                "timestamp": "2025-01-01",
                "type": "event_msg",
                "payload": {"type": "thread_settings_applied", "thread_settings": {"cwd": settings}},
            }),
        ];
        let rollout = Rollout {
            path: path.clone(),
            id: Some(THREAD_ID.into()),
        };
        let expected = |folder: &Path| {
            format!(
                "codex resume {THREAD_ID} --model o3 -C '{}'",
                folder.display()
            )
        };
        write_rollout(&path, &start, &records);
        for cd in [
            vec!["-C", "old"],
            vec!["-Cold"],
            vec!["-C=old"],
            vec!["--cd", "old"],
            vec!["--cd=old"],
        ] {
            let argv = ["codex", "--worktree", "--model", "o3"]
                .into_iter()
                .chain(cd)
                .map(OsString::from)
                .collect::<Vec<_>>();
            let invocation = Invocation {
                argv: argv.clone(),
                env: vec![],
            };
            let restore = |cwd| match resume(
                &argv,
                &invocation,
                cwd,
                Some(&rollout),
                &mut Default::default(),
            )
            .unwrap()
            {
                RestoreLine::Continuation(value) => {
                    assert!(value.submit);
                    assert_eq!(value.cwd, cwd);
                    value.line
                }
                RestoreLine::Arguments(_) => panic!("expected a Codex continuation"),
            };
            assert_eq!(restore(&start), expected(&settings));
            assert_eq!(
                restore(&alias),
                format!("codex resume {THREAD_ID} --model o3")
            );
        }

        let argv = ["codex", "--worktree", "--model", "o3", "prompt"].map(OsString::from);
        let invocation = Invocation {
            argv: argv.to_vec(),
            env: vec![],
        };
        let restore = || match resume(
            &argv,
            &invocation,
            &start,
            Some(&rollout),
            &mut Default::default(),
        )
        .unwrap()
        {
            RestoreLine::Continuation(value) => {
                assert!(!value.submit);
                value.line
            }
            RestoreLine::Arguments(_) => panic!("expected a Codex continuation"),
        };
        let payload = "a".repeat(MAX_TRANSCRIPT_BYTES as usize / 2);
        write_rollout(
            &path,
            &start,
            &[
                records[1].clone(),
                records[0].clone(),
                serde_json::json!({"type": "message", "payload": payload}),
            ],
        );
        assert_eq!(
            restore(),
            format!("codex resume {THREAD_ID} -C '{}'", turn.display())
        );

        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut file, records[1].to_string().as_bytes()).unwrap();
        assert_eq!(
            restore(),
            format!("codex resume {THREAD_ID} -C '{}'", turn.display())
        );

        write_rollout(
            &path,
            &settings,
            &[
                records[1].clone(),
                serde_json::json!({"type": "turn_context", "payload": {"cwd": 7}}),
            ],
        );
        assert_eq!(restore(), format!("codex resume {THREAD_ID}"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn undetermined_rollout_drops_the_worktree_flag_only_from_resume_lines() {
        let restore = |args: &[&str]| {
            let invocation = Invocation {
                argv: args.iter().map(OsString::from).collect(),
                env: vec![],
            };
            resume(
                &invocation.argv,
                &invocation,
                Path::new("/work"),
                None,
                &mut Default::default(),
            )
            .unwrap()
        };
        let RestoreLine::Continuation(value) = restore(&["codex", "--worktree", "-C", "src"])
        else {
            panic!("expected a Codex continuation")
        };
        assert!(value.submit);
        assert_eq!(value.line, "codex resume -C src");

        let RestoreLine::Arguments(value) = restore(&[
            "codex",
            "-c",
            "--worktree",
            "--worktree",
            "prompt",
            "--",
            "--worktree",
        ]) else {
            panic!("expected a Codex argument line")
        };
        assert_eq!(
            value.line,
            "codex -c --worktree --worktree prompt -- --worktree"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resume_keeps_typed_cd_when_the_transcript_cannot_be_read() {
        let scratch = Scratch::new();
        let rollout = Rollout {
            path: scratch.0.join("missing.jsonl"),
            id: Some(THREAD_ID.into()),
        };
        let invocation = Invocation {
            argv: ["codex", "resume", "--last", "--worktree", "-C", "src"]
                .map(OsString::from)
                .to_vec(),
            env: vec![],
        };
        let Some(RestoreLine::Continuation(value)) = resume(
            &invocation.argv,
            &invocation,
            &scratch.0,
            Some(&rollout),
            &mut Default::default(),
        ) else {
            panic!("expected a Codex continuation")
        };
        assert!(value.submit);
        assert_eq!(value.line, format!("codex resume {THREAD_ID} -C src"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resume_keeps_typed_cd_when_the_recorded_folder_is_missing() {
        let scratch = Scratch::new();
        let rollout = Rollout {
            path: scratch.0.join("rollout-worktree.jsonl"),
            id: Some(THREAD_ID.into()),
        };
        write_rollout(
            &rollout.path,
            &scratch.0,
            &[serde_json::json!({
                "type": "turn_context",
                "payload": {"cwd": scratch.0.join("missing")},
            })],
        );
        let invocation = Invocation {
            argv: ["codex", "resume", "--last", "--worktree", "--cd=src"]
                .map(OsString::from)
                .to_vec(),
            env: vec![],
        };
        let Some(RestoreLine::Continuation(value)) = resume(
            &invocation.argv,
            &invocation,
            &scratch.0,
            Some(&rollout),
            &mut Default::default(),
        ) else {
            panic!("expected a Codex continuation")
        };
        assert!(value.submit);
        assert_eq!(value.line, format!("codex resume {THREAD_ID} --cd=src"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resume_keeps_typed_cd_and_adds_none_when_the_recorded_folder_is_a_file() {
        let scratch = Scratch::new();
        let recorded_folder = scratch.0.join("file");
        fs::write(&recorded_folder, "").unwrap();
        let rollout = Rollout {
            path: scratch.0.join("rollout-worktree.jsonl"),
            id: Some(THREAD_ID.into()),
        };
        write_rollout(&rollout.path, &recorded_folder, &[]);

        for (cd, expected_suffix) in [(&["-C", "src"][..], " -C src"), (&[][..], "")] {
            let invocation = Invocation {
                argv: ["codex", "resume", "--last"]
                    .into_iter()
                    .chain(cd.iter().copied())
                    .map(OsString::from)
                    .collect(),
                env: vec![],
            };
            let Some(RestoreLine::Continuation(value)) = resume(
                &invocation.argv,
                &invocation,
                &scratch.0,
                Some(&rollout),
                &mut Default::default(),
            ) else {
                panic!("expected a Codex continuation")
            };
            assert!(value.submit);
            assert_eq!(
                value.line,
                format!("codex resume {THREAD_ID}{expected_suffix}")
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn conversation_cwd_is_unknown_when_a_large_transcript_has_no_folder_in_its_tail() {
        let scratch = Scratch::new();
        let path = scratch.0.join("rollout-worktree.jsonl");
        write_rollout(
            &path,
            &scratch.0,
            &[
                serde_json::json!({"type": "turn_context", "payload": {"cwd": scratch.0}}),
                serde_json::json!({"type": "message", "payload": "a".repeat(MAX_TRANSCRIPT_BYTES as usize)}),
            ],
        );
        let mut folders = ParsedFile::default();
        assert_eq!(
            folders
                .read(&path, parse_conversation_cwd)
                .map(|(_, cwd)| cwd),
            Some(&None)
        );
    }

    #[cfg(target_os = "macos")]
    pub(super) struct Scratch(pub(super) PathBuf);

    #[cfg(target_os = "macos")]
    impl Scratch {
        pub(super) fn new() -> Self {
            let path = std::env::temp_dir().join(format!("fief-codex-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn managed_worktree_fixture(repo: &Path, checkout: &Path) -> PathBuf {
        git(
            repo.parent().unwrap(),
            &["init", "-q", repo.to_str().unwrap()],
        );
        let tree = git(repo, &["mktree"]);
        let commit = git(repo, &["commit-tree", &tree, "-m", "fixture"]);
        git(
            repo,
            &[
                "worktree",
                "add",
                "--detach",
                "--no-checkout",
                checkout.to_str().unwrap(),
                &commit,
            ],
        );
        PathBuf::from(git(checkout, &["rev-parse", "--absolute-git-dir"])).join("codex-thread.json")
    }

    #[cfg(target_os = "macos")]
    pub(super) fn git(cwd: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env("GIT_AUTHOR_NAME", "Fief Test")
            .env("GIT_AUTHOR_EMAIL", "fief@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fief Test")
            .env("GIT_COMMITTER_EMAIL", "fief@example.invalid")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim_end().into()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn write_rollout(path: &Path, cwd: &Path, records: &[serde_json::Value]) {
        let meta = serde_json::json!({
            "type": "session_meta",
            "payload": {"id": THREAD_ID, "cwd": cwd, "originator": "codex-tui"},
        });
        let mut lines = format!("{meta}\n");
        for record in records {
            lines.push_str(&record.to_string());
            lines.push('\n');
        }
        fs::write(path, lines).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resume_uses_the_rollout_id_in_place_of_the_typed_id_and_last() {
        const TYPED_ID: &str = "0a1b2c3d-4e5f-4061-8723-456789abcdef";
        let argv = [
            "/opt/my tools/codex",
            "resume",
            TYPED_ID,
            "--last",
            "--model",
            "o3",
            "--no-daemon",
        ]
        .map(OsString::from);
        let invocation = Invocation {
            argv: argv.to_vec(),
            env: vec!["CODEX_HOME=/work/codex state".into()],
        };
        let cwd = Path::new("/work");
        let mut rollout = Rollout {
            path: "rollout-a.jsonl".into(),
            id: Some(THREAD_ID.into()),
        };
        let line = |rollout: Option<&Rollout>| {
            let Some(RestoreLine::Continuation(resume)) =
                resume(&argv, &invocation, cwd, rollout, &mut Default::default())
            else {
                panic!("expected a Codex continuation")
            };
            assert!(resume.submit);
            assert_eq!(resume.cwd, cwd);
            resume.line
        };

        let expected = |id| {
            format!(
                "CODEX_HOME='/work/codex state' '/opt/my tools/codex' resume {id} --model o3 --no-daemon"
            )
        };
        assert_eq!(line(Some(&rollout)), expected(THREAD_ID));
        assert_eq!(line(None), expected(TYPED_ID));
        rollout.id = Some("invalid id".into());
        assert_eq!(line(Some(&rollout)), expected(TYPED_ID));
    }

    #[test]
    fn codex_skips_null_token_info_and_reads_turn_context_independently() {
        let mut status = AgentStatus::default();
        parse_codex(
            [CODEX_USAGE, CODEX_CONTEXT, CODEX_TURN, CODEX_NULL].into_iter(),
            Some(THREAD_ID),
            &mut status,
        );
        assert_eq!(
            status,
            AgentStatus {
                model: Some("gpt-6.2-sol".into()),
                effort: Some("high".into()),
                context_tokens: Some(180593),
                context_window: Some(475000),
                last_response_unix_ms: Some(1_735_689_600_123),
            }
        );

        let long = CODEX_TURN.replace("gpt-6.2-sol", &"a".repeat(65));
        parse_codex([long].into_iter(), Some(THREAD_ID), &mut status);
        assert_eq!(
            status,
            AgentStatus {
                model: None,
                effort: Some("high".into()),
                context_tokens: Some(180593),
                context_window: Some(475000),
                last_response_unix_ms: None,
            }
        );
    }

    #[test]
    fn codex_fork_with_only_copied_usage_has_no_response_time() {
        let copied_usage = CODEX_USAGE.replace("00:00:00.123", "01:10:00.123");
        let mut status = AgentStatus::default();
        parse_codex(
            [copied_usage].into_iter(),
            Some(FORK_THREAD_ID),
            &mut status,
        );
        assert_eq!(status.last_response_unix_ms, None);
    }

    #[test]
    fn codex_fork_uses_the_new_response_time() {
        let copied_usage = CODEX_USAGE.replace("00:00:00.123", "01:10:00.123");
        let new_usage = CODEX_USAGE
            .replace(THREAD_ID, FORK_THREAD_ID)
            .replace(
                "019abcde-f012-7abc-8def-0123456789ac",
                "019abcde-f012-7abc-8def-0123456789bc",
            )
            .replace("turn_1", "turn_2")
            .replace("resp_1", "resp_2")
            .replace("00:00:00.123", "01:12:00.123");
        let mut status = AgentStatus::default();
        parse_codex(
            [copied_usage, new_usage].into_iter(),
            Some(FORK_THREAD_ID),
            &mut status,
        );
        assert_eq!(status.last_response_unix_ms, Some(1_735_693_920_123));
    }

    #[test]
    fn codex_resume_without_a_new_response_preserves_the_original_response_time() {
        let resumed_context = CODEX_TURN.replace("00:01:00", "01:10:00");
        let mut status = AgentStatus::default();
        parse_codex(
            [CODEX_USAGE, &resumed_context].into_iter(),
            Some(THREAD_ID),
            &mut status,
        );
        assert_eq!(status.last_response_unix_ms, Some(1_735_689_600_123));
    }

    #[test]
    fn codex_requires_a_thread_id_in_both_the_rollout_and_the_usage_record() {
        let usage_without_thread =
            CODEX_USAGE.replace(r#""thread_id":"019abcde-f012-7abc-8def-0123456789ab","#, "");
        for (usage, thread_id) in [
            (CODEX_USAGE, None),
            (usage_without_thread.as_str(), Some(THREAD_ID)),
        ] {
            let mut status = AgentStatus::default();
            parse_codex([usage].into_iter(), thread_id, &mut status);
            assert_eq!(status.last_response_unix_ms, None);
        }
    }

    #[test]
    fn codex_rate_limit_update_and_aborted_turn_preserve_the_usage_record_time() {
        let rate_limit_update = CODEX_CONTEXT.replace("00:00:00.456", "01:10:00.123");
        let aborted = r#"{"timestamp":"2025-01-01T01:10:01Z","type":"event_msg","payload":{"type":"turn_aborted","reason":"interrupted"}}"#;
        let mut status = AgentStatus::default();
        parse_codex(
            [
                CODEX_USAGE,
                CODEX_CONTEXT,
                CODEX_TURN,
                &rate_limit_update,
                aborted,
            ]
            .into_iter(),
            Some(THREAD_ID),
            &mut status,
        );
        assert_eq!(status.last_response_unix_ms, Some(1_735_689_600_123));
    }

    #[test]
    fn codex_uses_the_latest_usage_record_time_before_tool_output_and_token_count() {
        let latest = CODEX_USAGE
            .replace("00:00:00.123", "00:02:00.123")
            .replace("resp_1", "resp_2");
        let tool_output = r#"{"timestamp":"2025-01-01T00:02:20Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_1","output":"done"}}"#;
        let token_count = CODEX_CONTEXT.replace("00:00:00.456", "00:02:20.456");
        let mut status = AgentStatus::default();
        parse_codex(
            [
                CODEX_USAGE,
                CODEX_CONTEXT,
                CODEX_TURN,
                &latest,
                tool_output,
                &token_count,
            ]
            .into_iter(),
            Some(THREAD_ID),
            &mut status,
        );
        assert_eq!(status.last_response_unix_ms, Some(1_735_689_720_123));
    }

    #[test]
    fn codex_without_a_top_level_usage_record_has_no_response_time() {
        let compacted = r#"{"timestamp":"2025-01-01T00:00:00.123Z","type":"compacted","payload":{"latest_token_usage_record":{"response_id":"resp_1","usage":{"total_tokens":180593}}}}"#;
        let mut status = AgentStatus {
            last_response_unix_ms: Some(1_735_689_600_123),
            ..AgentStatus::default()
        };
        parse_codex(
            [compacted, CODEX_CONTEXT, CODEX_TURN].into_iter(),
            Some(THREAD_ID),
            &mut status,
        );
        assert_eq!(
            status,
            AgentStatus {
                model: Some("gpt-6.2-sol".into()),
                effort: Some("high".into()),
                context_tokens: Some(180593),
                context_window: Some(475000),
                last_response_unix_ms: None,
            }
        );
    }

    #[test]
    fn codex_does_not_carry_forward_an_earlier_usage_record_time() {
        for timestamp in ["", r#""timestamp":"invalid","#, r#""timestamp":123,"#] {
            let latest = CODEX_USAGE
                .replace(r#""timestamp":"2025-01-01T00:00:00.123Z","#, timestamp)
                .replace("resp_1", "resp_2");
            let mut status = AgentStatus::default();
            parse_codex(
                [CODEX_USAGE, CODEX_CONTEXT, CODEX_TURN, &latest, CODEX_NULL].into_iter(),
                Some(THREAD_ID),
                &mut status,
            );
            assert_eq!(status.context_tokens, Some(180593));
            assert_eq!(status.last_response_unix_ms, None);
        }
    }

    #[test]
    fn a_cut_first_line_and_unterminated_last_line_are_ignored() {
        let bytes = format!("{CODEX_TURN}\n{CODEX_USAGE}\n{CODEX_CONTEXT}\n{CODEX_TURN}");
        let mut status = AgentStatus::default();
        parse_codex(
            complete_lines(bytes.as_bytes(), false),
            Some(THREAD_ID),
            &mut status,
        );
        assert_eq!(
            status,
            AgentStatus {
                context_tokens: Some(180593),
                context_window: Some(475000),
                last_response_unix_ms: Some(1_735_689_600_123),
                ..AgentStatus::default()
            }
        );
        parse_codex(
            complete_lines(bytes.as_bytes(), true),
            Some(THREAD_ID),
            &mut status,
        );
        assert_eq!(status.model.as_deref(), Some("gpt-6.2-sol"));
    }
}
