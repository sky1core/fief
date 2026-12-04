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

fn possible_sync_end(span: &[u8], after_escape: bool) -> Option<usize> {
    let escape_end = |byte: &u8| matches!(*byte, 0x40..=0x7e | CAN | SUB);
    let first = span.iter().position(escape_end)?;
    let end = match span[first] {
        b'[' => first + 1 + span[first + 1..].iter().position(escape_end)?,
        _ if !after_escape => first,
        _ => return None,
    };
    (span[end] == b'h').then_some(end + 1)
}

pub enum SyncUpdate {
    Pending,
    Extended,
    Finished,
    RestartedAt(usize),
}

pub fn buffered_sync_update(bytes: &[u8], appended: usize) -> SyncUpdate {
    const END: &[u8; 8] = b"\x1b[?2026l";
    let start = (bytes.len() - appended).saturating_sub(END.len() - 1);
    let mut end = bytes.len();
    let mut restart = None;
    let mut spans = bytes[start..].rsplit(|&byte| byte == ESC).peekable();
    while let Some(span) = spans.next() {
        if spans.peek().is_none() {
            break;
        }
        let offset = end - span.len() - 1;
        match span {
            [b'[', b'?', b'2', b'0', b'2', b'6', b'h', ..] => restart = Some(offset),
            [b'[', b'?', b'2', b'0', b'2', b'6', b'l', ..] => {
                return match restart {
                    Some(offset) => SyncUpdate::RestartedAt(offset),
                    None => SyncUpdate::Finished,
                };
            }
            _ => {}
        }
        end = offset;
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

    pub fn scan(
        &mut self,
        bytes: &[u8],
        found: &mut Vec<(usize, Sequence)>,
        sync_ends: &mut Vec<usize>,
    ) {
        let mut offset = 0;
        for span in bytes.split(|&byte| byte == ESC) {
            let mut after_escape = offset != 0;
            if after_escape {
                self.scan_byte(ESC, offset, found);
            }
            let mut start = 0;
            for (index, &byte) in span.iter().enumerate() {
                if matches!(self.state, ScanState::Ground) {
                    break;
                }
                let count = found.len();
                self.scan_byte(byte, offset + index + 1, found);
                if found.len() != count {
                    let end = index + 1;
                    if let Some(sync_end) = possible_sync_end(&span[start..end], after_escape) {
                        sync_ends.push(offset + start + sync_end);
                    }
                    start = end;
                    after_escape = false;
                }
            }
            if let Some(sync_end) = possible_sync_end(&span[start..], after_escape) {
                sync_ends.push(offset + start + sync_end);
            }
            offset += span.len() + 1;
        }
    }

    fn scan_byte(&mut self, byte: u8, end: usize, found: &mut Vec<(usize, Sequence)>) {
        self.state = match self.state {
            ScanState::Ground => ScanState::Escape,
            ScanState::Escape => self.escape(byte, end, found),
            ScanState::Osc => match byte {
                BEL => self.finish(1, end, found),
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
            ScanState::OscEscape if byte == b'\\' => self.finish(2, end, found),
            ScanState::OscEscape => self.escape(byte, end, found),
        };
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
            scanner.scan(chunk, &mut found, &mut Vec::new());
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
