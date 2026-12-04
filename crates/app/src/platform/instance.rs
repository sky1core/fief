use std::{
    fs::OpenOptions,
    os::{fd::AsRawFd, unix::fs::DirBuilderExt},
    path::Path,
};

pub(super) fn acquire_instance_lock(dir: &Path) -> std::io::Result<std::fs::File> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("app.lock"))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::other("Fief is already running"));
    }
    Ok(file)
}
