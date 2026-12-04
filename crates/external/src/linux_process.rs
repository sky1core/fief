use crate::{process_terminal::ProcessTerminal, unix_command::program_name};
use std::{ffi::OsString, fs, os::unix::ffi::OsStringExt, path::PathBuf};

pub(crate) fn process_name(pid: i32) -> Option<String> {
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    program_name(cmdline.split(|&byte| byte == 0).next()?)
}

pub(crate) fn process_arguments(pid: i32) -> Option<Vec<OsString>> {
    let bytes = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let arguments = bytes.strip_suffix(&[0])?;
    Some(
        arguments
            .split(|&byte| byte == 0)
            .map(|arg| OsString::from_vec(arg.to_vec()))
            .collect(),
    )
}

pub fn process_cwd(pid: i32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

pub fn process_executable(pid: i32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/exe")).ok()
}

pub fn child_terminals(parent: i32) -> Option<Vec<ProcessTerminal>> {
    let mut children = Vec::new();
    for task in fs::read_dir(format!("/proc/{parent}/task")).ok()? {
        let task = task.ok()?;
        match fs::read_to_string(task.path().join("children")) {
            Ok(pids) => {
                for pid in pids.split_whitespace() {
                    children.push(pid.parse().ok()?);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    children.sort_unstable();
    children.dedup();
    Some(
        children
            .into_iter()
            .filter_map(|pid| child_terminal(parent, pid))
            .collect(),
    )
}

pub fn child_terminal(parent: i32, pid: i32) -> Option<ProcessTerminal> {
    let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat.rsplit(|&byte| byte == b')').next()?;
    let mut fields = fields
        .split(u8::is_ascii_whitespace)
        .filter(|part| !part.is_empty());
    let state = fields.next()?;
    let mut number = || {
        std::str::from_utf8(fields.next()?)
            .ok()?
            .parse::<i32>()
            .ok()
    };
    let ppid = number()?;
    let _group = number()?;
    let session = number()?;
    let device = number()? as u32;
    let foreground_group = number()?;
    if state == b"Z" || ppid != parent || session != pid || device == 0 {
        return None;
    }
    Some(ProcessTerminal {
        pid,
        device: libc::makedev(
            (device >> 8) & 0xfff,
            (device & 0xff) | ((device >> 12) & 0xfff00),
        ),
        foreground_group: (foreground_group > 0).then_some(foreground_group),
    })
}
