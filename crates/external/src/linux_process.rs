use crate::unix_command::program_name;
use std::{fs, path::PathBuf};

pub(crate) fn process_name(pid: i32) -> Option<String> {
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    program_name(cmdline.split(|&byte| byte == 0).next()?)
}

pub fn process_cwd(pid: i32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/cwd")).ok()
}
