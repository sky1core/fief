use crate::conversation::valid_label;
use crate::timestamp::parse_rfc3339_unix_ms;
#[cfg(target_os = "macos")]
use crate::{
    cli_options::{Takes, listed, option_groups, option_name},
    conversation::{FileVersion, ParsedFile},
    foreground::RestoreLine,
    macos_process::{Invocation, Process},
    unix_command::{env_prefix, spaced, typed_word, typed_words},
};
use fief_core::protocol::AgentStatus;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::{
    ffi::OsString,
    fs,
    io::Read,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
pub(crate) struct PlaceRecord<'a> {
    pub(crate) cwd: Option<PathBuf>,
    #[serde(borrow, rename = "toolUseResult")]
    result: Option<&'a RawValue>,
    #[serde(borrow)]
    message: Option<&'a RawValue>,
    #[serde(default)]
    is_error: bool,
}

impl PlaceRecord<'_> {
    pub(crate) fn edited_path(&self) -> Option<PathBuf> {
        #[derive(Deserialize)]
        struct Edit {
            #[serde(rename = "filePath")]
            file_path: Option<PathBuf>,
            notebook_path: Option<PathBuf>,
            error: Option<String>,
        }

        #[derive(Deserialize)]
        struct Message {
            content: Vec<ToolResult>,
        }

        #[derive(Deserialize)]
        struct ToolResult {
            #[serde(default)]
            is_error: bool,
        }

        let edit: Edit = serde_json::from_str(self.result?.get()).ok()?;
        if self.is_error || edit.error.is_some_and(|error| !error.is_empty()) {
            return None;
        }
        if let Some(message) = self.message
            && message.get().contains("\"is_error\"")
            && serde_json::from_str::<Message>(message.get())
                .ok()?
                .content
                .iter()
                .any(|result| result.is_error)
        {
            return None;
        }
        let path = match (edit.file_path, edit.notebook_path) {
            (Some(path), None) | (None, Some(path)) => path,
            _ => return None,
        };
        if path.is_absolute() {
            Some(path)
        } else {
            Some(
                self.cwd
                    .as_deref()
                    .filter(|cwd| cwd.is_absolute())?
                    .join(path),
            )
        }
    }
}

pub(crate) fn is_program(name: &str) -> bool {
    name == "claude"
}

#[cfg(target_os = "macos")]
const CLAUDE_SWITCHES: [&str; 3] = ["-c", "--continue", "--fork-session"];
#[cfg(target_os = "macos")]
const CLAUDE_SELECTORS: [&str; 5] = ["-r", "--resume", "--session-id", "--from-pr", "--teleport"];
#[cfg(target_os = "macos")]
const CLAUDE_VALUE: [&str; 24] = [
    "--agent",
    "--agents",
    "--append-system-prompt",
    "--autocompact",
    "--debug-file",
    "--effort",
    "--environment",
    "--fallback-model",
    "--input-format",
    "--json-schema",
    "--max-budget-usd",
    "--model",
    "-n",
    "--name",
    "--output-format",
    "--permission-mode",
    "--permission-prompts",
    "--plugin-dir",
    "--plugin-url",
    "--remote-control-session-name-prefix",
    "--setting-sources",
    "--settings",
    "--system-prompt",
    "--system-prompt-snapshot",
];
#[cfg(target_os = "macos")]
const CLAUDE_OPTIONAL_VALUE: [&str; 7] = [
    "--cloud",
    "-d",
    "--debug",
    "--prompt-suggestions",
    "--remote-control",
    "-w",
    "--worktree",
];
#[cfg(target_os = "macos")]
#[cfg(target_os = "macos")]
const CLAUDE_VALUES: [&str; 9] = [
    "--add-dir",
    "--allowedTools",
    "--allowed-tools",
    "--betas",
    "--disallowedTools",
    "--disallowed-tools",
    "--file",
    "--mcp-config",
    "--tools",
];
#[cfg(target_os = "macos")]
const CONFIG_DIR: &str = "CLAUDE_CONFIG_DIR";

#[cfg(target_os = "macos")]
pub(crate) fn resume(
    argv: &[OsString],
    invocation: &Invocation,
    conversation: &Conversation,
    cwd: &Path,
) -> Option<RestoreLine> {
    let typed = typed_words(argv.iter())?;
    let prefix = env_prefix(invocation, CONFIG_DIR)?;
    let resume = match conversation {
        Conversation::Saved(id, _) => format!(" --resume {id}"),
        Conversation::Unregistered => " --resume".to_owned(),
        Conversation::Unsaved => {
            let line = format!("{prefix}{}", typed.join(" "));
            return Some(if claude_options(&argv[1..]).is_some() {
                RestoreLine::continuation(line, true, cwd)
            } else {
                RestoreLine::arguments(line, cwd)
            });
        }
    };
    let selects = |word: &OsString| {
        word == "--"
            || CLAUDE_SWITCHES
                .iter()
                .chain(&CLAUDE_SELECTORS)
                .any(|selector| option_name(word) == selector.as_bytes())
    };
    Some(match claude_options(&argv[1..]) {
        Some(options) => RestoreLine::continuation(
            format!(
                "{prefix}{}{}{resume}",
                typed_word(&argv[0])?,
                spaced(typed_words(options.into_iter())?)
            ),
            true,
            cwd,
        ),
        None if !argv[1..].iter().any(selects) => {
            RestoreLine::continuation(format!("{prefix}{}{resume}", typed.join(" ")), false, cwd)
        }
        None => RestoreLine::arguments(format!("{prefix}{}", typed.join(" ")), cwd),
    })
}

#[cfg(target_os = "macos")]
fn claude_takes(name: &[u8]) -> Takes {
    if listed(&CLAUDE_SELECTORS, name) {
        Takes::ConversationId
    } else if listed(&CLAUDE_VALUE, name) {
        Takes::Value
    } else if listed(&CLAUDE_OPTIONAL_VALUE, name) {
        Takes::OptionalValue
    } else if listed(&CLAUDE_VALUES, name) {
        Takes::Values
    } else {
        Takes::Nothing
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn claude_options(args: &[OsString]) -> Option<Vec<&OsString>> {
    let groups = option_groups(args, claude_takes)?;
    Some(
        groups
            .into_iter()
            .filter(|group| {
                let name = option_name(&group[0]);
                !listed(&CLAUDE_SELECTORS, name) && !listed(&CLAUDE_SWITCHES, name)
            })
            .flatten()
            .collect(),
    )
}

#[cfg(target_os = "macos")]
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Conversation {
    Saved(String, PathBuf),
    Unsaved,
    Unregistered,
}

#[cfg(target_os = "macos")]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Registered {
    pid: i32,
    session_id: String,
    started_at: u64,
    cwd: String,
}

#[cfg(target_os = "macos")]
pub(crate) struct Conversations {
    registration_file: PathBuf,
    projects: PathBuf,
    registration: ParsedFile<Option<Registered>>,
    path: Option<ClaudePath>,
}

#[cfg(target_os = "macos")]
const TRANSCRIPT_SCAN_INTERVAL: Duration = Duration::from_secs(5);

#[cfg(target_os = "macos")]
struct ClaudePath {
    version: FileVersion,
    id: String,
    preferred: PathBuf,
    alternate: Option<PathBuf>,
    last_scan_miss: Option<Instant>,
}

#[cfg(target_os = "macos")]
impl Conversations {
    pub(crate) fn new(invocation: &Invocation, pid: i32) -> Option<Self> {
        let config = match invocation.var(CONFIG_DIR) {
            Some(dir) => PathBuf::from(dir),
            None => PathBuf::from(invocation.var("HOME")?).join(".claude"),
        };
        config.is_absolute().then(|| Self {
            registration_file: config.join("sessions").join(format!("{pid}.json")),
            projects: config.join("projects"),
            registration: ParsedFile::default(),
            path: None,
        })
    }

    pub(crate) fn read(&mut self, leader: &Process) -> (Conversation, Option<FileVersion>) {
        self.read_at(leader, Instant::now())
    }

    fn read_at(&mut self, leader: &Process, now: Instant) -> (Conversation, Option<FileVersion>) {
        let unregistered = (Conversation::Unregistered, None);
        let Some((version, Some(registered))) =
            self.registration.read(&self.registration_file, |file, _| {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).ok()?;
                Some(serde_json::from_slice(&bytes).ok())
            })
        else {
            return unregistered;
        };
        if registered.pid != leader.pid || registered.started_at < leader.started_unix_us / 1000 {
            return unregistered;
        }
        if self
            .path
            .as_ref()
            .is_none_or(|path| path.version != version)
        {
            let Ok(id) = uuid::Uuid::parse_str(&registered.session_id) else {
                return unregistered;
            };
            let id = id.hyphenated().to_string();
            let preferred = self
                .projects
                .join(claude_project_dir(&registered.cwd))
                .join(format!("{id}.jsonl"));
            self.path = Some(ClaudePath {
                version,
                id,
                preferred,
                alternate: None,
                last_scan_miss: None,
            });
        }
        let path = self.path.as_mut().unwrap();
        if let Some(version) = FileVersion::read(&path.preferred) {
            return (
                Conversation::Saved(path.id.clone(), path.preferred.clone()),
                Some(version),
            );
        }
        if let Some(alternate) = &path.alternate
            && let Some(version) = FileVersion::read(alternate)
        {
            return (
                Conversation::Saved(path.id.clone(), alternate.clone()),
                Some(version),
            );
        }
        if path
            .last_scan_miss
            .is_some_and(|last| now - last < TRANSCRIPT_SCAN_INTERVAL)
        {
            return (Conversation::Unsaved, None);
        }
        let transcript = path.preferred.file_name().unwrap();
        let found = fs::read_dir(&self.projects).ok().and_then(|dirs| {
            dirs.flatten().find_map(|dir| {
                let file = dir.path().join(transcript);
                let version = FileVersion::read(&file)?;
                Some((file, version))
            })
        });
        match found {
            Some((alternate, version)) => {
                path.alternate = Some(alternate.clone());
                path.last_scan_miss = None;
                (
                    Conversation::Saved(path.id.clone(), alternate),
                    Some(version),
                )
            }
            None => {
                path.alternate = None;
                path.last_scan_miss = Some(now);
                (Conversation::Unsaved, None)
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn claude_project_dir(cwd: &str) -> String {
    const MAX_NAME: usize = 200;
    let units: Vec<u16> = cwd.encode_utf16().collect();
    let name: String = units
        .iter()
        .map(|&unit| match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() => char::from(byte),
            _ => '-',
        })
        .collect();
    if name.len() <= MAX_NAME {
        return name;
    }
    let hash = units.iter().fold(0i32, |hash, &unit| {
        hash.wrapping_mul(31).wrapping_add(i32::from(unit))
    });
    let mut rest = hash.unsigned_abs();
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit(rest % 36, 36).unwrap());
        rest /= 36;
        if rest == 0 {
            break;
        }
    }
    format!(
        "{}-{}",
        &name[..MAX_NAME],
        digits.iter().rev().collect::<String>()
    )
}

pub(crate) fn parse_claude<T: AsRef<[u8]>>(
    lines: impl DoubleEndedIterator<Item = T>,
    status: &mut AgentStatus,
) -> Option<T> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Line {
        #[serde(rename = "type")]
        kind: Kind,
        is_sidechain: Option<bool>,
        effort: Option<String>,
        #[serde(default)]
        timestamp: serde_json::Value,
        message: Message,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Kind {
        Assistant,
    }

    #[derive(Deserialize)]
    struct Message {
        model: Option<String>,
        usage: Option<Usage>,
    }

    #[derive(Deserialize)]
    struct Usage {
        input_tokens: Option<u64>,
        cache_read_input_tokens: Option<u64>,
        cache_creation_input_tokens: Option<u64>,
    }

    for line in lines.rev() {
        let Ok(Line {
            kind: Kind::Assistant,
            is_sidechain,
            effort,
            timestamp,
            message:
                Message {
                    model,
                    usage: Some(usage),
                },
        }) = serde_json::from_slice(line.as_ref())
        else {
            continue;
        };
        if is_sidechain == Some(true) || model.as_deref() == Some("<synthetic>") {
            continue;
        }
        *status = AgentStatus {
            model: valid_label(model),
            effort: valid_label(effort),
            context_tokens: usage
                .input_tokens
                .and_then(|input| input.checked_add(usage.cache_read_input_tokens?))
                .and_then(|total| total.checked_add(usage.cache_creation_input_tokens?)),
            context_window: None,
            last_response_unix_ms: timestamp.as_str().and_then(parse_rfc3339_unix_ms),
        };
        return Some(line);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLAUDE: &str = r#"{"timestamp":"2025-01-01T09:00:00.123+09:00","type":"assistant","isSidechain":false,"effort":"high","message":{"model":"claude-fable-5-2","usage":{"input_tokens":2,"cache_read_input_tokens":105891,"cache_creation_input_tokens":3369,"output_tokens":699}}}"#;

    #[test]
    fn claude_uses_the_last_main_response_with_usage() {
        let later = CLAUDE.replace("09:00:00.123", "10:00:00.000");
        let sidechain = later.replace("false", "true").replace("high", "low");
        let synthetic = later.replace("claude-fable-5-2", "<synthetic>");
        let mut status = AgentStatus::default();
        parse_claude([CLAUDE, &sidechain, &synthetic].into_iter(), &mut status);
        assert_eq!(
            status,
            AgentStatus {
                model: Some("claude-fable-5-2".into()),
                effort: Some("high".into()),
                context_tokens: Some(109262),
                context_window: None,
                last_response_unix_ms: Some(1_735_689_600_123),
            }
        );

        let missing =
            r#"{"type":"assistant","message":{"model":"claude","usage":{"input_tokens":10}}}"#;
        parse_claude([missing].into_iter(), &mut status);
        assert_eq!(
            status,
            AgentStatus {
                model: Some("claude".into()),
                ..AgentStatus::default()
            }
        );
    }

    #[test]
    fn claude_does_not_carry_forward_an_earlier_response_time() {
        for timestamp in ["", r#""timestamp":"invalid","#, r#""timestamp":123,"#] {
            let latest = format!(
                r#"{{{timestamp}"type":"assistant","message":{{"model":"claude","usage":{{"input_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}}}}"#
            );
            let mut status = AgentStatus::default();
            parse_claude([CLAUDE].into_iter(), &mut status);
            assert!(status.last_response_unix_ms.is_some());
            parse_claude([CLAUDE, &latest].into_iter(), &mut status);
            assert_eq!(
                status,
                AgentStatus {
                    model: Some("claude".into()),
                    context_tokens: Some(10),
                    ..AgentStatus::default()
                }
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn registration_tracks_a_late_moved_transcript_and_rejects_a_reused_pid() {
        let scratch = tempfile::tempdir().unwrap();
        let config = scratch.path();
        let id = "0a1b2c3d-4e5f-4061-8723-456789abcdef";
        let pid = 42;
        let registration = config.join("sessions/42.json");
        let projects = config.join("projects");
        let preferred = projects.join("-work").join(format!("{id}.jsonl"));
        let alternate = projects.join("moved").join(format!("{id}.jsonl"));
        fs::create_dir_all(registration.parent().unwrap()).unwrap();
        fs::create_dir_all(alternate.parent().unwrap()).unwrap();
        fs::create_dir_all(preferred.parent().unwrap()).unwrap();
        let mut variable = OsString::from("CLAUDE_CONFIG_DIR=");
        variable.push(config);
        let invocation = Invocation {
            argv: vec!["claude".into()],
            env: vec![variable],
        };
        let mut process = Process {
            pid,
            ppid: 1,
            group: pid,
            euid: 1,
            did_exec: true,
            started_unix_us: 1000,
            command: "claude".into(),
        };
        let mut conversations = Conversations::new(&invocation, pid).unwrap();
        let record = |started_at| {
            fs::write(
                &registration,
                serde_json::json!({
                    "pid": pid, "sessionId": id, "startedAt": started_at, "cwd": "/work"
                })
                .to_string(),
            )
            .unwrap();
        };
        let now = Instant::now();
        assert!(matches!(
            conversations.read(&process).0,
            Conversation::Unregistered
        ));
        record(1);
        assert!(matches!(
            conversations.read_at(&process, now).0,
            Conversation::Unsaved
        ));
        fs::write(&alternate, CLAUDE).unwrap();
        let before_retry = now + TRANSCRIPT_SCAN_INTERVAL - Duration::from_millis(1);
        assert!(matches!(
            conversations.read_at(&process, before_retry).0,
            Conversation::Unsaved
        ));
        fs::write(&preferred, CLAUDE).unwrap();
        assert!(matches!(conversations.read_at(&process, before_retry).0,
            Conversation::Saved(_, path) if path == preferred));
        let parked = config.join("parked.jsonl");
        fs::rename(&preferred, &parked).unwrap();
        let retry = now + TRANSCRIPT_SCAN_INTERVAL;
        assert!(matches!(conversations.read_at(&process, retry).0,
            Conversation::Saved(_, path) if path == alternate));
        fs::rename(&alternate, &parked).unwrap();
        assert!(matches!(
            conversations.read_at(&process, retry).0,
            Conversation::Unsaved
        ));
        process.started_unix_us = 2000;
        assert!(matches!(
            conversations.read(&process).0,
            Conversation::Unregistered
        ));
        record(2);
        fs::rename(&parked, &alternate).unwrap();
        assert!(matches!(conversations.read_at(&process, retry).0,
            Conversation::Saved(_, path) if path == alternate));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn claude_transcript_folders_follow_the_cli_naming() {
        assert_eq!(
            claude_project_dir("/private/tmp/project/alpha"),
            "-private-tmp-project-alpha"
        );
        assert_eq!(
            claude_project_dir("/srv/me/작업/🦀 crab"),
            "-srv-me-------crab"
        );
        let long = format!("/deep/{}end", "segment-".repeat(30));
        assert_eq!(
            claude_project_dir(&long),
            format!("{}-oc91ln", &long.replace('/', "-")[..200])
        );
        let negative = format!("/n/{}10", "x".repeat(200));
        assert_eq!(
            claude_project_dir(&negative),
            format!("-n-{}-scsvsh", "x".repeat(197))
        );
    }
}
