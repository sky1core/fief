use crate::{
    file_uri::working_directory_uri_path,
    notifications::{Notification, OSC_9_PREFIX, OSC_777_PREFIX, parse_notification},
    shell_integration::{self, CommandSequence},
};
use std::{path::PathBuf, process::Command};

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
pub(crate) const MAX_SEQUENCE_BYTES: usize = 4096;
const PROMPT_PREFIX: &[u8] = b"133;A";
const CWD_PREFIX: &[u8] = b"7;";
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
pub const PROGRAM_STATUS_QUERY_REPLY: &[u8] =
    b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\";

pub fn configure_command(command: &mut Command, program: &str, version: &str) {
    command
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env("TERM_PROGRAM", program)
        .env("TERM_PROGRAM_VERSION", version);
}

pub fn focus_report(focused: bool) -> Vec<u8> {
    if focused { b"\x1b[I" } else { b"\x1b[O" }.to_vec()
}

pub fn dim_terminal_text(line: &str) -> String {
    format!("\x1b[2m{}\x1b[0m\r\n", line.replace('\n', "\r\n"))
}

pub fn append_paste(bytes: &mut Vec<u8>, line: &str, bracketed: bool) {
    if bracketed {
        bytes.extend_from_slice(PASTE_START);
    }
    bytes.extend_from_slice(line.as_bytes());
    if bracketed {
        bytes.extend_from_slice(PASTE_END);
    }
}

pub fn submits_a_line(input: &[u8]) -> bool {
    !input.starts_with(PASTE_START) && input.iter().any(|&byte| byte == b'\r' || byte == b'\n')
}

pub fn possible_sync_start_ends(bytes: &[u8]) -> impl Iterator<Item = usize> + '_ {
    let mut offset = 0;
    let escape_end = |byte: &u8| matches!(*byte, 0x40..=0x7e | CAN | SUB);
    bytes.split(|&byte| byte == ESC).filter_map(move |span| {
        let start = offset;
        offset += span.len() + 1;
        let first = span.iter().position(escape_end)?;
        let end = match span[first] {
            b'[' => first + 1 + span[first + 1..].iter().position(escape_end)?,
            _ if start == 0 => first,
            _ => return None,
        };
        (span[end] == b'h').then_some(start + end + 1)
    })
}

pub enum SyncUpdate {
    Pending,
    Extended,
    Finished,
    RestartedAt(usize),
}

pub fn buffered_sync_update(bytes: &[u8], appended: usize) -> SyncUpdate {
    const BEGIN: &[u8; 8] = b"\x1b[?2026h";
    const END: &[u8; 8] = b"\x1b[?2026l";
    let start = (bytes.len() - appended).saturating_sub(END.len() - 1);
    let tail = &bytes[start..];
    if !tail.contains(&ESC) {
        return SyncUpdate::Pending;
    }
    let mut restart = None;
    for (offset, escape) in tail.windows(END.len()).enumerate().rev() {
        if escape == BEGIN {
            restart = Some(start + offset);
        } else if escape == END {
            return match restart {
                Some(offset) => SyncUpdate::RestartedAt(offset),
                None => SyncUpdate::Finished,
            };
        }
    }
    if restart.is_some() {
        SyncUpdate::Extended
    } else {
        SyncUpdate::Pending
    }
}

#[derive(Debug, PartialEq)]
pub enum Sequence {
    ProgramStatus(Vec<u8>),
    CommandReport(CommandSequence),
    WorkingDirectory(Option<PathBuf>),
    PromptStart,
    Reset,
    Notification(Notification),
}

#[derive(Clone, Copy, Default)]
enum ScanState {
    #[default]
    Ground,
    Escape,
    Osc,
    OscEscape,
}

pub struct Scanner {
    program_status_prefix: &'static [u8],
    state: ScanState,
    body: Vec<u8>,
}

impl Scanner {
    pub fn new(program_status_prefix: &'static [u8]) -> Self {
        Self {
            program_status_prefix,
            state: ScanState::default(),
            body: Vec::new(),
        }
    }

    /// Appends each completed sequence with the offset just past its terminator in `bytes`.
    pub fn scan(&mut self, bytes: &[u8], found: &mut Vec<(usize, Sequence)>) {
        let mut index = 0;
        while index < bytes.len() {
            if let ScanState::Ground = self.state {
                match bytes[index..].iter().position(|&byte| byte == ESC) {
                    Some(offset) => index += offset,
                    None => return,
                }
            }
            let byte = bytes[index];
            index += 1;
            self.state = match self.state {
                ScanState::Ground => ScanState::Escape,
                ScanState::Escape => self.escape(byte, index, found),
                ScanState::Osc => match byte {
                    BEL => self.finish(1, index, found),
                    ESC => ScanState::OscEscape,
                    CAN | SUB => ScanState::Ground,
                    _ => {
                        self.body.push(byte);
                        if self.collecting() {
                            ScanState::Osc
                        } else {
                            ScanState::Ground
                        }
                    }
                },
                ScanState::OscEscape if byte == b'\\' => self.finish(2, index, found),
                ScanState::OscEscape => self.escape(byte, index, found),
            };
        }
    }

    fn escape(&mut self, byte: u8, end: usize, found: &mut Vec<(usize, Sequence)>) -> ScanState {
        match byte {
            b']' => {
                self.body.clear();
                ScanState::Osc
            }
            b'c' => {
                found.push((end, Sequence::Reset));
                ScanState::Ground
            }
            ESC => ScanState::Escape,
            _ => ScanState::Ground,
        }
    }

    fn collecting(&self) -> bool {
        let body = self.body.as_slice();
        2 + body.len() < self.sequence_limit()
            && [
                self.program_status_prefix,
                shell_integration::REPORT_PREFIX,
                PROMPT_PREFIX,
                CWD_PREFIX,
                OSC_9_PREFIX,
                OSC_777_PREFIX,
            ]
            .iter()
            .any(|prefix| {
                if body.len() <= prefix.len() {
                    prefix.starts_with(body)
                } else {
                    body.starts_with(prefix)
                }
            })
    }

    fn sequence_limit(&self) -> usize {
        if self.body.starts_with(shell_integration::REPORT_PREFIX) {
            shell_integration::MAX_SEQUENCE_BYTES
        } else {
            MAX_SEQUENCE_BYTES
        }
    }

    fn finish(
        &mut self,
        terminator: usize,
        end: usize,
        found: &mut Vec<(usize, Sequence)>,
    ) -> ScanState {
        if 2 + self.body.len() + terminator <= self.sequence_limit() {
            if let Some(report) = self.body.strip_prefix(self.program_status_prefix) {
                found.push((end, Sequence::ProgramStatus(report.to_vec())));
            } else if let Some(report) = self.body.strip_prefix(shell_integration::REPORT_PREFIX) {
                found.push((
                    end,
                    Sequence::CommandReport(CommandSequence(report.to_vec())),
                ));
            } else if let Some(rest) = self.body.strip_prefix(PROMPT_PREFIX)
                && (rest.is_empty() || rest[0] == b';')
            {
                found.push((end, Sequence::PromptStart));
            } else if let Some(cwd) = self.body.strip_prefix(CWD_PREFIX) {
                found.push((
                    end,
                    Sequence::WorkingDirectory(
                        std::str::from_utf8(cwd)
                            .ok()
                            .and_then(working_directory_uri_path),
                    ),
                ));
            } else if let Some(notification) = parse_notification(&self.body) {
                found.push((end, Sequence::Notification(notification)));
            }
        }
        self.body.clear();
        ScanState::Ground
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn scan_all(chunks: &[&[u8]]) -> Vec<(usize, usize, Sequence)> {
        let mut scanner = Scanner::new(b"test;");
        let mut result = Vec::new();
        for (chunk_index, chunk) in chunks.iter().enumerate() {
            let mut found = Vec::new();
            scanner.scan(chunk, &mut found);
            result.extend(
                found
                    .into_iter()
                    .map(|(end, sequence)| (chunk_index, end, sequence)),
            );
        }
        result
    }

    #[test]
    fn only_typed_line_breaks_submit_a_line() {
        assert!(submits_a_line(b"\r"));
        assert!(submits_a_line(b"ls\n"));
        assert!(!submits_a_line(b"\x1b[D"));
        assert!(!submits_a_line(b"\x1b[200~first\nsecond\x1b[201~"));
    }
}
