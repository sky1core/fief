use super::{FileVersion, open};
use memchr::memrchr_iter;
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    os::unix::fs::FileExt,
    path::Path,
};

const CHUNK_BYTES: usize = 64 * 1024;

pub(crate) struct IncrementalLines<T>(Option<Snapshot<T>>);

struct Snapshot<T> {
    identity: (u64, u64),
    length: u64,
    next_line: u64,
    value: T,
}

impl<T> Default for IncrementalLines<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T: Clone + Default + PartialEq> IncrementalLines<T> {
    pub(crate) fn value(&self) -> Option<&T> {
        self.0.as_ref().map(|snapshot| &snapshot.value)
    }

    pub(crate) fn read(
        &mut self,
        path: &Path,
        version: FileVersion,
        mut visit: impl FnMut(&mut T, &[u8], bool, bool) -> bool,
    ) -> Option<bool> {
        let identity = version.identity();
        let length = version.length;
        let previous = self.0.as_ref().filter(|old| old.identity == identity);
        if previous.is_some_and(|old| old.length == length) {
            return Some(false);
        }
        let mut file = open(path)?;
        let opened = FileVersion::from_metadata(&file.metadata().ok()?)?;
        if !version.same_file(opened) || opened.length < length {
            return None;
        }
        let (next_line, value) = match previous.filter(|old| old.length < length) {
            Some(old) => {
                let mut value = old.value.clone();
                let next_line = read_append(&mut file, length, old.next_line, |line, first| {
                    visit(&mut value, line, first, false);
                })?;
                (next_line, value)
            }
            None => {
                let mut value = T::default();
                let next_line = scan_backwards(&file, length, |line, first| {
                    visit(&mut value, line, first, true)
                })?;
                (next_line, value)
            }
        };
        let changed = self.value() != Some(&value);
        self.0 = Some(Snapshot {
            identity,
            length,
            next_line,
            value,
        });
        Some(changed)
    }
}

fn scan_backwards(
    file: &File,
    length: u64,
    mut visit: impl FnMut(&[u8], bool) -> bool,
) -> Option<u64> {
    let mut chunk = [0; CHUNK_BYTES];
    let mut spanning_line = Vec::new();
    let mut end = length;
    let mut next_line = None;
    while end != 0 {
        let start = end.saturating_sub(CHUNK_BYTES as u64);
        let bytes = &mut chunk[..(end - start) as usize];
        file.read_exact_at(bytes, start).ok()?;
        let line_starts = memrchr_iter(b'\n', bytes)
            .map(|index| index + 1)
            .chain((start == 0).then_some(0));
        let mut line_end = bytes.len();
        for line_start in line_starts {
            if let Some(next_line) = next_line {
                let part = &bytes[line_start..line_end];
                let line = if spanning_line.is_empty() {
                    part
                } else {
                    spanning_line.extend(part.iter().rev());
                    spanning_line.reverse();
                    &spanning_line
                };
                if visit(line, start == 0 && line_start == 0) {
                    return Some(next_line);
                }
                spanning_line.clear();
            } else {
                next_line = Some(start + line_start as u64);
            }
            line_end = line_start.saturating_sub(1);
        }
        if next_line.is_some() {
            spanning_line.extend(bytes[..line_end].iter().rev());
        }
        end = start;
    }
    Some(next_line.unwrap_or(0))
}

fn read_append(
    file: &mut File,
    length: u64,
    offset: u64,
    mut visit: impl FnMut(&[u8], bool),
) -> Option<u64> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut input = BufReader::new(file.take(length - offset));
    let mut position = offset;
    let mut line = Vec::new();
    while position < length {
        line.clear();
        let read = input.read_until(b'\n', &mut line).ok()?;
        if read == 0 {
            return None;
        }
        let Some(line) = line.strip_suffix(b"\n") else {
            break;
        };
        visit(line, position == 0);
        position += read as u64;
    }
    Some(position)
}
