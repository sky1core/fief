use crate::{claude::parse_claude, codex::parse_codex};
use fief_core::protocol::AgentStatus;
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata, OpenOptions},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::SystemTime,
};

pub(crate) const MAX_TRANSCRIPT_BYTES: u64 = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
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
    fn from_metadata(metadata: &Metadata) -> Option<Self> {
        metadata.is_file().then_some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            modified: metadata.modified().ok()?,
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    fn read(path: &Path) -> Option<Self> {
        Self::from_metadata(&fs::metadata(path).ok()?)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn modified(self) -> SystemTime {
        self.modified
    }
}

fn open(path: &Path) -> Option<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .ok()
}

#[cfg(target_os = "macos")]
pub(crate) struct ParsedFile<T>(Option<(FileVersion, T)>);

#[cfg(target_os = "macos")]
impl<T> Default for ParsedFile<T> {
    fn default() -> Self {
        Self(None)
    }
}

#[cfg(target_os = "macos")]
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
    fn path(&self) -> &Path {
        match self {
            Self::Claude(path) | Self::Codex { path, .. } => path,
        }
    }

    pub fn has_updates(&self, last_read: Option<FileVersion>) -> bool {
        FileVersion::read(self.path()).is_some_and(|current| last_read != Some(current))
    }

    pub fn read_status(
        &self,
        last_read: Option<FileVersion>,
        mut status: AgentStatus,
    ) -> Option<(FileVersion, AgentStatus)> {
        if !self.has_updates(last_read) {
            return None;
        }
        let mut file = open(self.path())?;
        let version = FileVersion::from_metadata(&file.metadata().ok()?)?;
        if last_read == Some(version) {
            return None;
        }
        if last_read.is_some_and(|previous| {
            previous.device != version.device || previous.inode != version.inode
        }) {
            status = AgentStatus::default();
        }
        let (bytes, starts_on_line) = read_transcript_tail(&mut file, version.length)?;
        let lines = complete_lines(&bytes, starts_on_line);
        match self {
            Self::Claude(_) => parse_claude(lines, &mut status),
            Self::Codex { thread_id, .. } => {
                parse_codex(
                    lines,
                    thread_id.as_deref().and_then(OsStr::to_str),
                    &mut status,
                );
            }
        }
        Some((version, status))
    }
}

pub(crate) fn read_transcript_tail(file: &mut File, file_length: u64) -> Option<(Vec<u8>, bool)> {
    let length = file_length.min(MAX_TRANSCRIPT_BYTES);
    let start = file_length - length;
    let starts_on_line = if start == 0 {
        true
    } else {
        file.seek(SeekFrom::Start(start - 1)).ok()?;
        let mut preceding = [0];
        file.read_exact(&mut preceding).ok()?;
        preceding[0] == b'\n'
    };
    let mut bytes = vec![0; length as usize];
    file.read_exact(&mut bytes).ok()?;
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
