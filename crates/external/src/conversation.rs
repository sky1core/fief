mod incremental;
mod place;

pub(crate) use incremental::IncrementalLines;
pub use place::ConversationPlaceReader;

use crate::{
    claude::parse_claude,
    codex::{parse_codex_records, session_start_cwd},
};
use fief_core::protocol::AgentStatus;
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata, OpenOptions},
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::SystemTime,
};

pub(crate) const MAX_TRANSCRIPT_BYTES: u64 = 1024 * 1024;
const MAX_VERIFIED_SUFFIX_BYTES: u64 = 128 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConversationFile {
    Claude(PathBuf),
    Codex {
        path: PathBuf,
        thread_id: Option<OsString>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FileVersion {
    device: u64,
    inode: u64,
    pub(crate) length: u64,
    modified: SystemTime,
    changed: (i64, i64),
}

impl FileVersion {
    pub(crate) fn from_metadata(metadata: &Metadata) -> Option<Self> {
        metadata.is_file().then_some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            modified: metadata.modified().ok()?,
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    pub(crate) fn read(path: &Path) -> Option<Self> {
        Self::from_metadata(&fs::metadata(path).ok()?)
    }

    pub(crate) fn same_file(self, other: Self) -> bool {
        self.identity() == other.identity()
    }

    pub(crate) fn identity(self) -> (u64, u64) {
        (self.device, self.inode)
    }
}

pub(crate) fn open(path: &Path) -> Option<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .ok()
}

pub(crate) struct ParsedFile<T>(Option<(FileVersion, T)>);

impl<T> Default for ParsedFile<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> ParsedFile<T> {
    pub(crate) fn read(
        &mut self,
        path: &Path,
        parse: impl FnOnce(&mut File, FileVersion) -> Option<T>,
    ) -> Option<(FileVersion, &T)> {
        let version = FileVersion::read(path)?;
        if !self
            .0
            .as_ref()
            .is_some_and(|(previous, _)| *previous == version)
        {
            let mut file = open(path)?;
            let version = FileVersion::from_metadata(&file.metadata().ok()?)?;
            let parsed = parse(&mut file, version)?;
            self.0 = Some((version, parsed));
        }
        self.0.as_ref().map(|(version, parsed)| (*version, parsed))
    }
}

impl ConversationFile {
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::Claude(path) => path.file_stem()?.to_str(),
            Self::Codex { thread_id, .. } => thread_id.as_deref()?.to_str(),
        }
    }

    fn path(&self) -> &Path {
        match self {
            Self::Claude(path) | Self::Codex { path, .. } => path,
        }
    }
}

#[derive(Default)]
pub struct ConversationReader {
    file: Option<ConversationFile>,
    transcript: Option<Transcript>,
}

#[derive(Default)]
pub struct ConversationDetails {
    pub status: AgentStatus,
    pub cwd: Option<PathBuf>,
}

struct Transcript {
    version: FileVersion,
    details: ConversationDetails,
    turn_at: Option<u64>,
    context_at: Option<u64>,
    response_at: Option<u64>,
    cwd_at: Option<u64>,
    suffix: Option<VerifiedSuffix>,
}

struct VerifiedSuffix {
    bytes: Vec<u8>,
    next_line: usize,
}

impl ConversationReader {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn read(
        &mut self,
        file: &ConversationFile,
        observed: Option<FileVersion>,
    ) -> Option<(FileVersion, &ConversationDetails)> {
        let version = observed.or_else(|| FileVersion::read(file.path()))?;
        if self.file.as_ref() == Some(file)
            && let Some(previous) = &self.transcript
            && previous.version == version
        {
            return self
                .transcript
                .as_ref()
                .map(|transcript| (transcript.version, &transcript.details));
        }
        let mut input = open(file.path())?;
        let opened_version = FileVersion::from_metadata(&input.metadata().ok()?)?;
        if matches!(file, ConversationFile::Codex { .. })
            && observed.is_some_and(|observed| observed != opened_version)
        {
            return None;
        }
        let version = opened_version;
        let previous = (self.file.as_ref() == Some(file))
            .then_some(self.transcript.as_ref())
            .flatten()
            .filter(|previous| previous.version.same_file(version));
        if !previous.is_some_and(|previous| previous.version == version) {
            self.transcript = Some(Transcript::read(&mut input, file, version, previous)?);
            self.file = Some(file.clone());
        }
        self.transcript
            .as_ref()
            .map(|transcript| (transcript.version, &transcript.details))
    }
}

impl Transcript {
    fn read(
        input: &mut File,
        file: &ConversationFile,
        version: FileVersion,
        previous: Option<&Self>,
    ) -> Option<Self> {
        let tail_start = version.length.saturating_sub(MAX_TRANSCRIPT_BYTES);
        let append = previous.and_then(|old| old.read_append(input, version));
        let extending = append.is_some();
        let (bytes, parse_from, starts_on_line) = match append {
            Some((bytes, next_line)) => {
                let start = version.length - bytes.len() as u64;
                let skip = tail_start.saturating_sub(start) as usize;
                let parse_from = next_line.max(skip);
                let starts_on_line = parse_from == next_line || bytes[parse_from - 1] == b'\n';
                (bytes, parse_from, starts_on_line)
            }
            None => {
                let (bytes, starts_on_line) = read_transcript_tail(input, version.length)?;
                (bytes, 0, starts_on_line)
            }
        };
        let absolute_start = version.length - bytes.len() as u64;
        let position =
            |line: &[u8]| absolute_start + (line.as_ptr().addr() - bytes.as_ptr().addr()) as u64;
        let lines = || complete_lines(&bytes[parse_from..], starts_on_line);
        let mut status =
            previous.map_or_else(AgentStatus::default, |old| old.details.status.clone());
        let within_tail = |offset: u64| offset >= tail_start;
        let prior = previous.filter(|_| extending);
        let mut turn_at = None;
        let mut context_at = None;
        let mut cwd_at = None;
        let mut cwd = None;
        let response_at;
        let earliest = match file {
            ConversationFile::Claude(_) => {
                response_at = parse_claude(lines(), &mut status)
                    .map(position)
                    .or_else(|| prior?.response_at.filter(|&offset| within_tail(offset)));
                response_at
            }
            ConversationFile::Codex { thread_id, .. } => {
                let thread_id = thread_id.as_deref().and_then(OsStr::to_str);
                let timestamp = status.last_response_unix_ms;
                let records = parse_codex_records(lines(), thread_id, &mut status, position);
                turn_at = records
                    .turn_at
                    .or_else(|| prior?.turn_at.filter(|&offset| within_tail(offset)));
                context_at = records
                    .context_at
                    .or_else(|| prior?.context_at.filter(|&offset| within_tail(offset)));
                response_at = records.response_at.or_else(|| {
                    let offset = prior?.response_at.filter(|&offset| within_tail(offset))?;
                    status.last_response_unix_ms = timestamp;
                    Some(offset)
                });
                if let Some((offset, folder)) = records.cwd {
                    cwd_at = Some(offset);
                    cwd = folder;
                } else if absolute_start == 0 && parse_from == 0 && starts_on_line {
                    cwd = lines().next().and_then(session_start_cwd);
                    cwd_at = cwd.as_ref().map(|_| 0);
                } else if let Some(old) = prior
                    && let Some(offset) = old.cwd_at.filter(|&offset| within_tail(offset))
                {
                    cwd_at = Some(offset);
                    cwd = old.details.cwd.clone();
                }
                (|| {
                    let offset = turn_at?.min(context_at?).min(cwd_at?);
                    Some(if thread_id.is_some() {
                        offset.min(response_at?)
                    } else {
                        offset
                    })
                })()
            }
        };
        let start = earliest.unwrap_or(tail_start).saturating_sub(1);
        let suffix = (|| {
            if version.length - start > MAX_VERIFIED_SUFFIX_BYTES {
                return None;
            }
            let index = start.checked_sub(absolute_start)? as usize;
            let mut bytes = bytes;
            bytes.drain(..index);
            let next_line = bytes
                .iter()
                .rposition(|&byte| byte == b'\n')
                .map_or(0, |last| last + 1);
            Some(VerifiedSuffix { bytes, next_line })
        })();
        Some(Self {
            version,
            details: ConversationDetails { status, cwd },
            turn_at,
            context_at,
            response_at,
            cwd_at,
            suffix,
        })
    }

    fn read_append(&self, input: &File, version: FileVersion) -> Option<(Vec<u8>, usize)> {
        let suffix = self.suffix.as_ref()?;
        let added = version.length.checked_sub(self.version.length)?;
        if added == 0 || added >= MAX_TRANSCRIPT_BYTES {
            return None;
        }
        let start = self.version.length - suffix.bytes.len() as u64;
        let mut bytes = vec![0; suffix.bytes.len() + added as usize];
        input.read_exact_at(&mut bytes, start).ok()?;
        bytes
            .starts_with(&suffix.bytes)
            .then_some((bytes, suffix.next_line))
    }
}

pub(crate) fn read_transcript_tail(file: &mut File, file_length: u64) -> Option<(Vec<u8>, bool)> {
    let length = file_length.min(MAX_TRANSCRIPT_BYTES);
    let start = file_length - length;
    let starts_on_line = if start == 0 {
        true
    } else {
        let mut preceding = [0];
        file.read_exact_at(&mut preceding, start - 1).ok()?;
        preceding[0] == b'\n'
    };
    let mut bytes = vec![0; length as usize];
    file.read_exact_at(&mut bytes, start).ok()?;
    Some((bytes, starts_on_line))
}

pub(crate) fn complete_lines(
    bytes: &[u8],
    starts_on_line: bool,
) -> impl DoubleEndedIterator<Item = &[u8]> {
    let start = if starts_on_line {
        0
    } else {
        bytes
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(bytes.len(), |i| i + 1)
    };
    bytes[start..]
        .split_inclusive(|&byte| byte == b'\n')
        .filter_map(|line| line.strip_suffix(b"\n"))
}

pub(crate) fn valid_label(value: Option<String>) -> Option<String> {
    value.filter(|text| (1..=64).contains(&text.len()) && !text.chars().any(char::is_control))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const THREAD_ID: &str = "019abcde-f012-7abc-8def-0123456789ab";
    const MODEL: &str =
        r#"{"type":"turn_context","payload":{"model":"model-a","effort":"high","cwd":"/first"}}"#;
    const USAGE: &str = r#"{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"total_tokens":12},"model_context_window":40}}}"#;

    fn read_tail(path: &Path, mut status: AgentStatus) -> ConversationDetails {
        let mut input = File::open(path).unwrap();
        let length = input.metadata().unwrap().len();
        let (bytes, starts_on_line) = read_transcript_tail(&mut input, length).unwrap();
        let lines = || complete_lines(&bytes, starts_on_line);
        let records = parse_codex_records(lines(), Some(THREAD_ID), &mut status, |_| 0);
        let cwd = records.cwd.map(|(_, cwd)| cwd).unwrap_or_else(|| {
            (length <= MAX_TRANSCRIPT_BYTES)
                .then(|| session_start_cwd(lines().next()?))
                .flatten()
        });
        ConversationDetails { status, cwd }
    }

    #[test]
    fn incremental_codex_read_matches_tail_after_appends_rewrites_and_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let file = ConversationFile::Codex {
            path: path.clone(),
            thread_id: Some(THREAD_ID.into()),
        };
        let padding = " ".repeat(1024);
        let initial = format!("{padding}\n{MODEL}\n{USAGE}\n");
        let timestamp = format!(
            r#"{{"type":"token_usage_record","timestamp":"2025-01-01T00:00:00Z","payload":{{"thread_id":"{THREAD_ID}"}}}}"#,
        );
        let cwd_update = r#"{"type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"cwd":"/second"}}}"#;
        let mut reader = ConversationReader::default();
        let mut status = AgentStatus::default();
        let mut verify = |expect_model: Option<&str>, expect_cwd: Option<&str>, replaced: bool| {
            let expected = read_tail(
                &path,
                if replaced {
                    AgentStatus::default()
                } else {
                    status.clone()
                },
            );
            let (_, actual) = reader.read(&file, None).unwrap();
            assert_eq!(actual.status, expected.status);
            assert_eq!(actual.cwd, expected.cwd);
            assert_eq!(actual.status.model.as_deref(), expect_model);
            assert_eq!(actual.cwd.as_deref(), expect_cwd.map(Path::new));
            status = actual.status.clone();
        };
        fs::write(&path, &initial).unwrap();
        verify(Some("model-a"), Some("/first"), false);

        let append = |bytes: &str| {
            OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(bytes.as_bytes())
                .unwrap()
        };
        append(&timestamp[..40]);
        verify(Some("model-a"), Some("/first"), false);
        append(&timestamp[40..]);
        verify(Some("model-a"), Some("/first"), false);
        append(&format!("\n{cwd_update}\n"));
        verify(Some("model-a"), Some("/second"), false);

        let rewritten = fs::read_to_string(&path)
            .unwrap()
            .replace("model-a", "model-b");
        let old_length = fs::metadata(&path).unwrap().len();
        fs::write(&path, rewritten).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), old_length);
        verify(Some("model-b"), Some("/second"), false);

        append(&format!("{padding}\n"));
        verify(Some("model-b"), Some("/second"), false);
        let model_at = fs::read_to_string(&path).unwrap().find("model-b").unwrap();
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .write_all_at(b"model-c", model_at as u64)
            .unwrap();
        append(&format!("{padding}\n"));
        verify(Some("model-c"), Some("/second"), false);

        fs::write(&path, format!("{USAGE}\n")).unwrap();
        verify(Some("model-c"), None, false);
        let replacement = dir.path().join("replacement");
        fs::write(&replacement, format!("{USAGE}\n")).unwrap();
        fs::rename(replacement, &path).unwrap();
        verify(None, None, true);
    }

    #[test]
    fn moving_tail_drops_an_old_timestamp_and_folder_but_keeps_the_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let file = ConversationFile::Codex {
            path: path.clone(),
            thread_id: Some(THREAD_ID.into()),
        };
        let timestamp = format!(
            r#"{{"type":"token_usage_record","timestamp":"2025-01-01T00:00:00Z","payload":{{"thread_id":"{THREAD_ID}"}}}}"#,
        );
        let filler = " ".repeat(MAX_TRANSCRIPT_BYTES as usize - 64);
        fs::write(&path, format!("{timestamp}\n{MODEL}\n")).unwrap();
        let mut reader = ConversationReader::default();
        let (_, first) = reader.read(&file, None).unwrap();
        assert!(first.status.last_response_unix_ms.is_some());
        assert_eq!(first.cwd.as_deref(), Some(Path::new("/first")));
        let mut append = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(append, "{filler}").unwrap();

        let (_, later) = reader.read(&file, None).unwrap();
        assert_eq!(later.status.last_response_unix_ms, None);
        assert_eq!(later.cwd, None);
        assert_eq!(later.status.model.as_deref(), Some("model-a"));
    }

    #[test]
    fn codex_status_does_not_read_a_replacement_for_the_observed_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        fs::write(&path, format!("{MODEL}\n")).unwrap();
        let observed = FileVersion::read(&path).unwrap();
        let replacement = dir.path().join("replacement");
        fs::write(
            &replacement,
            format!("{}\n", MODEL.replace("model-a", "model-b")),
        )
        .unwrap();
        fs::rename(replacement, &path).unwrap();

        let file = ConversationFile::Codex {
            path: path.clone(),
            thread_id: Some(THREAD_ID.into()),
        };
        let mut reader = ConversationReader::default();
        assert!(reader.read(&file, Some(observed)).is_none());
        let (_, details) = reader.read(&file, FileVersion::read(&path)).unwrap();
        assert_eq!(details.status.model.as_deref(), Some("model-b"));
    }

    #[test]
    fn claude_only_publishes_complete_main_responses_from_the_observed_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude.jsonl");
        let file = ConversationFile::Claude(path.clone());
        let response = |model| {
            format!(
                r#"{{"type":"assistant","message":{{"model":"{model}","usage":{{"input_tokens":10,"cache_read_input_tokens":1,"cache_creation_input_tokens":2}}}}}}"#,
            )
        };
        fs::write(&path, format!("{}\n", response("claude-a"))).unwrap();
        let mut reader = ConversationReader::default();
        let version = FileVersion::read(&path).unwrap();
        let (_, first) = reader.read(&file, Some(version)).unwrap();
        assert_eq!(first.status.model.as_deref(), Some("claude-a"));
        assert_eq!(first.status.context_tokens, Some(13));

        let mut append = OpenOptions::new().append(true).open(&path).unwrap();
        write!(append, "{}", response("claude-b")).unwrap();
        let (_, partial) = reader.read(&file, FileVersion::read(&path)).unwrap();
        assert_eq!(partial.status.model.as_deref(), Some("claude-a"));
        writeln!(append).unwrap();
        let (_, complete) = reader.read(&file, FileVersion::read(&path)).unwrap();
        assert_eq!(complete.status.model.as_deref(), Some("claude-b"));
    }
}
