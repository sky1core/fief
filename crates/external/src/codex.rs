use crate::timestamp::parse_rfc3339_unix_ms;
#[cfg(target_os = "macos")]
use crate::{
    cli_options::conversation_id,
    conversation::{ConversationFile, FileVersion},
    foreground::RestoreLine,
    macos_process::Invocation,
    unix_command::path_lookup,
};
use crate::{
    cli_options::{listed, option_name},
    conversation::valid_label,
    unix_command::typed_word,
};
use fief_core::protocol::AgentStatus;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::{
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};
#[cfg(target_os = "macos")]
use std::{
    fs,
    io::{self, BufRead, BufReader, Read},
};

#[cfg(target_os = "macos")]
mod cwd;
mod edits;
#[cfg(target_os = "macos")]
mod names;
#[cfg(target_os = "macos")]
mod shared;
#[cfg(target_os = "macos")]
mod title;
#[cfg(target_os = "macos")]
pub use cwd::RolloutCwd;
pub(crate) use edits::edited_paths;
#[cfg(target_os = "macos")]
pub use names::{
    DefaultTitle, SessionIndexVersion, ThreadLabels, may_show_project, session_index_path,
};
#[cfg(target_os = "macos")]
pub use shared::{RolloutHeaderCache, RolloutProbe};
#[cfg(target_os = "macos")]
pub use title::{TitleRolloutLookup, TitleRollouts, TitleThreadId};

pub const PICKER_COMMAND: &str = "codex resume";

pub fn is_program(name: &str) -> bool {
    name == "codex"
}

#[cfg(target_os = "macos")]
const MANAGED_PACKAGE_ROOT: &str = "CODEX_MANAGED_PACKAGE_ROOT";

const CODEX_VALUE: &[&str] = &[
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

const CODEX_FLAGS: &[&str] = &[
    "--strict-config",
    "--oss",
    "--approve-for-me",
    "--dangerously-bypass-approvals-and-sandbox",
    "--dangerously-bypass-hook-trust",
    "--search",
    "--no-alt-screen",
    "--no-daemon",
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

#[cfg(all(test, target_os = "macos"))]
fn resume(
    argv: &[OsString],
    invocation: &Invocation,
    cwd: &Path,
    rollout: Option<&Rollout>,
    transcripts: &mut crate::conversation::ConversationReader,
) -> Option<RestoreLine> {
    let id = rollout.and_then(Rollout::conversation_id);
    let folder = id
        .and_then(|_| {
            transcripts
                .read(&rollout?.conversation_file(), None)?
                .1
                .cwd
                .clone()
        })
        .and_then(|folder| resume_folder(cwd, folder));
    resume_command(argv, invocation, cwd, id, folder.as_ref())
}

#[cfg(target_os = "macos")]
pub(crate) fn resume_folder(cwd: &Path, folder: PathBuf) -> Option<(PathBuf, bool)> {
    let canonical = folder.canonicalize().ok()?;
    canonical.is_dir().then(|| {
        let needs_cd = cwd.canonicalize().is_ok_and(|cwd| cwd != canonical);
        (folder, needs_cd)
    })
}

#[cfg(target_os = "macos")]
pub(crate) fn resume_command(
    argv: &[OsString],
    invocation: &Invocation,
    cwd: &Path,
    id: Option<&OsString>,
    folder: Option<&(PathBuf, bool)>,
) -> Option<RestoreLine> {
    Some(RestoreLine::continuation(
        restore_line(
            argv,
            invocation.var("CODEX_HOME"),
            id.map(OsString::as_os_str),
            folder,
        )?,
        true,
        cwd,
    ))
}

pub fn picker_from_command(line: &str) -> Option<String> {
    let mut words = shlex::Shlex::new(crate::unix_command::literal_command_prefix(line))
        .map(OsString::from)
        .peekable();
    let mut home = None;
    read_shell_assignments(&mut words, &mut home);
    let _ = words.next_if(|word| word == "command");
    if words
        .next_if(|word| Path::new(word).file_name() == Some(OsStr::new("env")))
        .is_some()
    {
        read_shell_assignments(&mut words, &mut home);
        if words.peek()?.as_bytes().starts_with(b"-") {
            return None;
        }
    }
    let argv: Vec<_> = words.collect();
    let program = Path::new(argv.first()?).file_name()?.to_str()?;
    is_program(program)
        .then(|| restore_line(&argv, home.as_deref(), None, None))
        .flatten()
}

fn read_shell_assignments(
    words: &mut std::iter::Peekable<impl Iterator<Item = OsString>>,
    home: &mut Option<OsString>,
) {
    while let Some((name, value)) = words.peek().and_then(|word| shell_assignment(word)) {
        if name == b"CODEX_HOME" {
            *home = Some(OsStr::from_bytes(value).to_owned());
        }
        words.next();
    }
}

fn shell_assignment(word: &OsStr) -> Option<(&[u8], &[u8])> {
    let word = word.as_bytes();
    let equals = word.iter().position(|&byte| byte == b'=')?;
    let (name, value) = (&word[..equals], &word[equals + 1..]);
    let (first, rest) = name.split_first()?;
    (first.is_ascii_alphabetic() || *first == b'_')
        .then_some(())
        .filter(|_| rest.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_'))?;
    Some((name, value))
}

fn restore_line(
    argv: &[OsString],
    home: Option<&OsStr>,
    id: Option<&OsStr>,
    folder: Option<&(PathBuf, bool)>,
) -> Option<String> {
    let is_option = |word: &OsString| word.as_bytes().starts_with(b"-") && word != "-";
    let mut words = Vec::new();
    if let Some(home) = home {
        words.push(format!("CODEX_HOME={}", typed_word(home)?));
    }
    words.push(typed_word(argv.first()?)?);
    let id = match id {
        Some(id) => Some(typed_word(id)?),
        None => None,
    };
    let mut selector_at = None;
    let mut first_positional = true;
    let mut has_cd = false;
    let mut args = argv[1..].iter().peekable();
    while let Some(word) = args.next() {
        if word == "--" {
            break;
        }
        if !is_option(word) {
            if first_positional && word == "resume" {
                selector_at = Some(words.len());
            }
            first_positional = false;
            continue;
        }

        let bytes = word.as_bytes();
        let name = if bytes.starts_with(b"--") {
            option_name(word)
        } else {
            &bytes[..2]
        };
        let attached = bytes.len() != name.len();
        if matches!(name, b"-i" | b"--image") {
            if !attached {
                while args.next_if(|word| !is_option(word)).is_some() {}
            }
            continue;
        }
        let value = if !attached && listed(CODEX_VALUE, name) {
            let Some(value) = args
                .next_if(|word| !is_option(word))
                .and_then(|word| typed_word(word))
            else {
                break;
            };
            Some(value)
        } else if listed(CODEX_VALUE, name) || (!attached && listed(CODEX_FLAGS, name)) {
            None
        } else {
            break;
        };
        if let Some((folder, needs_cd)) = folder
            && matches!(name, b"-C" | b"--cd")
        {
            if *needs_cd {
                words.extend(["-C".to_owned(), typed_word(folder.as_os_str())?]);
            }
            has_cd = true;
            continue;
        }
        let Some(option) = typed_word(word) else {
            break;
        };
        words.push(option);
        words.extend(value);
    }
    let selector_at = selector_at.unwrap_or(words.len());
    words.splice(
        selector_at..selector_at,
        std::iter::once("resume".to_owned()).chain(id),
    );
    if let Some((folder, true)) = folder
        && !has_cd
    {
        words.extend(["-C".to_owned(), typed_word(folder.as_os_str())?]);
    }
    Some(words.join(" "))
}

#[cfg(target_os = "macos")]
#[derive(Clone)]
pub struct Rollout {
    pub path: PathBuf,
    pub version: Option<FileVersion>,
    pub id: Option<OsString>,
}

#[cfg(target_os = "macos")]
impl Rollout {
    pub(crate) fn conversation_id(&self) -> Option<&OsString> {
        self.id.as_ref().filter(|id| conversation_id(id))
    }

    pub fn conversation_file(&self) -> ConversationFile {
        ConversationFile::Codex {
            path: self.path.clone(),
            thread_id: self.id.clone(),
        }
    }
}

#[cfg(target_os = "macos")]
fn is_rollout(path: &Path) -> bool {
    path.file_name()
        .map(OsStr::as_bytes)
        .is_some_and(|name| name.starts_with(b"rollout-") && name.ends_with(b".jsonl"))
}

#[cfg(target_os = "macos")]
const SESSION_META_LIMIT: u64 = 1024 * 1024;

#[derive(Deserialize)]
struct SessionMeta {
    id: String,
    cwd: PathBuf,
    #[serde(rename = "originator")]
    _originator: String,
}

#[cfg(target_os = "macos")]
fn read_session_header(reader: impl Read) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    BufReader::new(reader.take(SESSION_META_LIMIT)).read_until(b'\n', &mut line)?;
    Ok(line)
}

#[cfg(target_os = "macos")]
fn read_session_meta(reader: impl Read) -> io::Result<Option<SessionMeta>> {
    Ok(read_session_header(reader)?
        .strip_suffix(b"\n")
        .and_then(parse_session_meta_line))
}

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

pub(crate) fn cwd_update(line: &[u8]) -> Option<Option<PathBuf>> {
    if memchr::memmem::find(line, b"turn_context").is_none()
        && memchr::memmem::find(line, b"thread_settings_applied").is_none()
    {
        return None;
    }
    let record: TranscriptLine<'_> = serde_json::from_str(std::str::from_utf8(line).ok()?).ok()?;
    parse_cwd_update(&record.kind, record.payload)
}

pub(crate) fn session_start_cwd(line: &[u8]) -> Option<PathBuf> {
    let meta = parse_session_meta_line(line)?;
    meta.cwd.is_absolute().then_some(meta.cwd)
}

#[derive(Deserialize)]
struct TranscriptLine<'a> {
    #[serde(rename = "type")]
    kind: RecordKind,
    #[serde(borrow)]
    payload: Option<&'a RawValue>,
    #[serde(borrow)]
    timestamp: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RecordKind {
    TurnContext,
    EventMsg,
    TokenUsageRecord,
}

#[derive(Default)]
struct FolderFields<'a> {
    cwd: Option<&'a RawValue>,
    kind: Option<&'a RawValue>,
    thread_settings: Option<&'a RawValue>,
}

impl<'de> Deserialize<'de> for FolderFields<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{IgnoredAny, MapAccess, Visitor};
        use std::fmt;

        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Cwd,
            Type,
            ThreadSettings,
            #[serde(other)]
            Ignored,
        }

        struct Fields;

        impl<'de> Visitor<'de> for Fields {
            type Value = FolderFields<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a Codex payload object")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = FolderFields::default();
                while let Some(field) = map.next_key()? {
                    match field {
                        Field::Cwd => fields.cwd = map.next_value()?,
                        Field::Type => fields.kind = map.next_value()?,
                        Field::ThreadSettings => fields.thread_settings = map.next_value()?,
                        Field::Ignored => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(fields)
            }
        }

        deserializer.deserialize_map(Fields)
    }
}

fn absolute_cwd(raw: Option<&RawValue>) -> Option<PathBuf> {
    let path: PathBuf = serde_json::from_str(raw?.get()).ok()?;
    path.is_absolute().then_some(path)
}

fn parse_cwd_update(kind: &RecordKind, payload: Option<&RawValue>) -> Option<Option<PathBuf>> {
    match kind {
        RecordKind::TurnContext => Some(absolute_cwd(
            payload
                .and_then(|payload| serde_json::from_str::<FolderFields>(payload.get()).ok())
                .and_then(|fields| fields.cwd),
        )),
        RecordKind::EventMsg => {
            let fields: FolderFields = serde_json::from_str(payload?.get()).ok()?;
            let kind = serde_json::from_str::<String>(fields.kind?.get()).ok()?;
            if kind != "thread_settings_applied" {
                return None;
            }
            let settings = fields
                .thread_settings
                .and_then(|settings| serde_json::from_str::<FolderFields>(settings.get()).ok());
            Some(absolute_cwd(settings.and_then(|settings| settings.cwd)))
        }
        RecordKind::TokenUsageRecord => None,
    }
}

#[cfg(test)]
pub(crate) fn parse_codex(
    lines: impl DoubleEndedIterator<Item = impl AsRef<[u8]>>,
    thread_id: Option<&str>,
    status: &mut AgentStatus,
) {
    parse_codex_records(lines, thread_id, status, |_| 0);
}

#[derive(Default)]
pub(crate) struct CodexRecords {
    pub(crate) turn_at: Option<u64>,
    pub(crate) context_at: Option<u64>,
    pub(crate) response_at: Option<u64>,
    pub(crate) cwd: Option<(u64, Option<PathBuf>)>,
}

pub(crate) fn parse_codex_records(
    lines: impl DoubleEndedIterator<Item = impl AsRef<[u8]>>,
    thread_id: Option<&str>,
    status: &mut AgentStatus,
    position: impl Fn(&[u8]) -> u64,
) -> CodexRecords {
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

    let mut records = CodexRecords::default();
    status.last_response_unix_ms = None;
    for line in lines.rev() {
        let line = line.as_ref();
        let Ok(record) = serde_json::from_slice::<TranscriptLine>(line) else {
            continue;
        };
        if records.cwd.is_none()
            && let Some(cwd) = parse_cwd_update(&record.kind, record.payload)
        {
            records.cwd = Some((position(line), cwd));
        }
        let needs_status = match record.kind {
            RecordKind::TurnContext => records.turn_at.is_none(),
            RecordKind::EventMsg => records.context_at.is_none(),
            RecordKind::TokenUsageRecord => thread_id.is_some() && records.response_at.is_none(),
        };
        if needs_status
            && let Some(payload) = record.payload
            && let Ok(payload) = serde_json::from_str::<Payload>(payload.get())
        {
            match record.kind {
                RecordKind::TurnContext => {
                    status.model = valid_label(payload.model);
                    status.effort = valid_label(payload.effort);
                    records.turn_at = Some(position(line));
                }
                RecordKind::EventMsg => {
                    if let (Some(EventKind::TokenCount), Some(info)) = (payload.kind, payload.info)
                    {
                        status.context_tokens =
                            info.last_token_usage.and_then(|usage| usage.total_tokens);
                        status.context_window = info.model_context_window;
                        records.context_at = Some(position(line));
                    }
                }
                RecordKind::TokenUsageRecord if thread_id == payload.thread_id.as_deref() => {
                    status.last_response_unix_ms = record
                        .timestamp
                        .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
                        .as_deref()
                        .and_then(parse_rfc3339_unix_ms);
                    records.response_at = Some(position(line));
                }
                RecordKind::TokenUsageRecord => {}
            }
        }
        if records.turn_at.is_some()
            && records.context_at.is_some()
            && (thread_id.is_none() || records.response_at.is_some())
            && records.cwd.is_some()
        {
            break;
        }
    }
    records
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::complete_lines;
    #[cfg(target_os = "macos")]
    use crate::conversation::{ConversationReader, MAX_TRANSCRIPT_BYTES};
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
        assert_eq!(meta._originator, "codex-tui");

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
            version: None,
            path: path.clone(),
            id: Some(THREAD_ID.into()),
        };
        let expected = |folder: &Path| {
            format!(
                "codex --model o3 -C '{}' resume {THREAD_ID}",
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
            let argv = ["codex", "--model", "o3"]
                .into_iter()
                .chain(cd)
                .chain(["--worktree"])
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
                format!("codex --model o3 resume {THREAD_ID}")
            );
        }

        let argv = ["codex", "--model", "o3", "prompt"].map(OsString::from);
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
                assert!(value.submit);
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
        let expected_turn = format!(
            "codex --model o3 resume {THREAD_ID} -C '{}'",
            turn.display()
        );
        assert_eq!(restore(), expected_turn);

        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut file, records[1].to_string().as_bytes()).unwrap();
        assert_eq!(restore(), expected_turn);

        write_rollout(
            &path,
            &settings,
            &[
                records[1].clone(),
                serde_json::json!({"type": "turn_context", "payload": {"cwd": 7}}),
            ],
        );
        assert_eq!(restore(), format!("codex --model o3 resume {THREAD_ID}"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn undetermined_rollout_uses_the_picker_and_drops_worktree() {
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
        assert_eq!(value.line, "codex resume");

        let RestoreLine::Continuation(value) = restore(&[
            "codex",
            "-c",
            "--worktree",
            "--worktree",
            "prompt",
            "--",
            "--worktree",
        ]) else {
            panic!("expected a Codex continuation")
        };
        assert!(value.submit);
        assert_eq!(value.line, "codex resume");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resume_keeps_typed_cd_when_the_transcript_cannot_be_read() {
        let scratch = Scratch::new();
        let rollout = Rollout {
            version: None,
            path: scratch.0.join("missing.jsonl"),
            id: Some(THREAD_ID.into()),
        };
        let invocation = Invocation {
            argv: ["codex", "resume", "-C", "src", "--last", "--worktree"]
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
            version: None,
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
            argv: ["codex", "resume", "--cd=src", "--last", "--worktree"]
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
            version: None,
            path: scratch.0.join("rollout-worktree.jsonl"),
            id: Some(THREAD_ID.into()),
        };
        write_rollout(&rollout.path, &recorded_folder, &[]);

        for (cd, expected_suffix) in [(&["-C", "src"][..], " -C src"), (&[][..], "")] {
            let invocation = Invocation {
                argv: ["codex", "resume"]
                    .into_iter()
                    .chain(cd.iter().copied())
                    .chain(["--last"])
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
        let file = ConversationFile::Codex {
            path,
            thread_id: None,
        };
        assert_eq!(
            ConversationReader::default()
                .read(&file, None)
                .unwrap()
                .1
                .cwd,
            None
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
    fn codex_resume_discards_user_content_and_keeps_only_session_options() {
        let confirmed = OsString::from(THREAD_ID);
        let mut failures = Vec::new();
        for (args, before, after, resuming) in [
            (&["resume", "--image=shot.png", "A"][..], "", "", false),
            (&["resume", "--image=shot.png", "A"][..], "", "", true),
            (
                &["resume", "A", "요청", "--image", "shot.png"][..],
                "",
                "",
                false,
            ),
            (
                &["--model", "M1", "resume", "A", "--model", "M2"][..],
                " --model M1",
                " --model M2",
                true,
            ),
            (
                &["resume", "--model=M", "--unknown", "A", "--search"][..],
                "",
                " --model=M",
                false,
            ),
            (&["--search", "-mM", "요청"][..], " --search -mM", "", true),
            (
                &[
                    "resume",
                    "-im.png",
                    "-pP",
                    "-sworkspace-write",
                    "-a=never",
                    "-c",
                    "key=true",
                ][..],
                "",
                " -pP -sworkspace-write -a=never -c key=true",
                true,
            ),
        ] {
            let invocation = Invocation {
                argv: ["codex"]
                    .into_iter()
                    .chain(args.iter().copied())
                    .map(OsString::from)
                    .collect(),
                env: vec![],
            };
            let id = resuming.then_some(&confirmed);
            let Some(RestoreLine::Continuation(value)) =
                resume_command(&invocation.argv, &invocation, Path::new("/work"), id, None)
            else {
                panic!("expected a Codex continuation for {args:?}");
            };
            let selector = if resuming {
                format!(" {THREAD_ID}")
            } else {
                String::new()
            };
            let expected = format!("codex{before} resume{selector}{after}");
            if value.line != expected || !value.submit {
                failures.push(format!(
                    "{args:?}: got {:?} (submit={}), expected {expected:?} (submit=true)",
                    value.line, value.submit
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn resume_replaces_a_session_id_on_either_side_of_model_options() {
        const TYPED_ID: &str = "0a1b2c3d-4e5f-4061-8723-456789abcdef";
        let confirmed = OsString::from(THREAD_ID);
        for (args, before, after) in [
            (&["resume", "--model", "M", TYPED_ID][..], "", " --model M"),
            (&["resume", TYPED_ID, "--model", "M"][..], "", " --model M"),
            (&["--model", "M", "resume", TYPED_ID][..], " --model M", ""),
            (&["resume", "-mM", "--", TYPED_ID][..], "", " -mM"),
            (
                &["resume", "named session", "--model=M"][..],
                "",
                " --model=M",
            ),
            (
                &["resume", "--model", "M", "--search", "--last"][..],
                "",
                " --model M --search",
            ),
            (&["resume", "--adapt-to-new-release", TYPED_ID][..], "", ""),
            (&["resume", TYPED_ID, "--model"][..], "", ""),
            (
                &[
                    "resume", "--image", "a.png", "b.png", "--model", "M", TYPED_ID,
                ][..],
                "",
                " --model M",
            ),
        ] {
            let invocation = Invocation {
                argv: ["codex"]
                    .into_iter()
                    .chain(args.iter().copied())
                    .map(OsString::from)
                    .collect(),
                env: vec![],
            };
            for (id, expected) in [
                (None, format!("codex{before} resume{after}")),
                (
                    Some(&confirmed),
                    format!("codex{before} resume {THREAD_ID}{after}"),
                ),
            ] {
                let restored =
                    resume_command(&invocation.argv, &invocation, Path::new("/work"), id, None);
                let Some(RestoreLine::Continuation(resume)) = restored else {
                    panic!("expected a Codex continuation for {args:?}");
                };
                assert_eq!(resume.line, expected);
                assert!(resume.submit);
            }
        }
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
            version: None,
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

        let prefix = "CODEX_HOME='/work/codex state' '/opt/my tools/codex' resume";
        assert_eq!(line(Some(&rollout)), format!("{prefix} {THREAD_ID}"));
        let picker = prefix;
        assert_eq!(line(None), picker);
        rollout.id = Some("invalid id".into());
        assert_eq!(line(Some(&rollout)), picker);

        let argv = ["codex", "resume", TYPED_ID, "start another request"].map(OsString::from);
        let Some(RestoreLine::Continuation(picker)) =
            resume_command(&argv, &invocation, cwd, None, None)
        else {
            panic!("expected a Codex picker");
        };
        assert_eq!(picker.line, "CODEX_HOME='/work/codex state' codex resume");
        assert!(picker.submit);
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
