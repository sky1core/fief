use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, openat, statat, unlinkat};
use std::{fs::File, io};

pub(crate) fn remove_open_directory(
    parent: &File,
    name: &std::ffi::CStr,
    opened: &File,
    cancelled: &impl Fn() -> bool,
) -> io::Result<()> {
    remove_directory(parent, name, opened, cancelled, None)
}

#[cfg(target_os = "macos")]
pub(crate) fn remove_writable_directory(
    parent: &File,
    name: &std::ffi::OsStr,
    opened: &File,
    cancelled: &impl Fn() -> bool,
) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(name.as_bytes())?;
    remove_directory(
        parent,
        &name,
        opened,
        cancelled,
        Some(unsafe { libc::getuid() }),
    )
}

fn remove_directory(
    parent: &File,
    name: &std::ffi::CStr,
    opened: &File,
    cancelled: &impl Fn() -> bool,
    writable_uid: Option<u32>,
) -> io::Result<()> {
    let identity = rustix::fs::fstat(opened)?;
    for entry in Dir::read_from(opened)? {
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let stat = match statat(opened, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(rustix::io::Errno::NOENT) => continue,
            Err(error) => return Err(error.into()),
        };
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            let original = Mode::from_raw_mode(stat.st_mode);
            let writable = writable_uid == Some(stat.st_uid) && !original.contains(Mode::RWXU);
            if writable {
                if stat.st_dev != identity.st_dev {
                    return Err(io::Error::other(
                        "directory changed or contains a nested filesystem",
                    ));
                }
                rustix::fs::chmodat(
                    opened,
                    name,
                    original | Mode::RWXU,
                    AtFlags::SYMLINK_NOFOLLOW,
                )?;
            }
            let remove = || {
                let child = File::from(openat(
                    opened,
                    name,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?);
                let child_identity = rustix::fs::fstat(&child)?;
                if child_identity.st_dev != identity.st_dev
                    || stat.st_dev != child_identity.st_dev
                    || stat.st_ino != child_identity.st_ino
                {
                    return Err(io::Error::other(
                        "directory changed or contains a nested filesystem",
                    ));
                }
                remove_directory(opened, name, &child, cancelled, writable_uid)
            };
            if let Err(error) = remove() {
                if writable {
                    rustix::fs::chmodat(opened, name, original, AtFlags::SYMLINK_NOFOLLOW)?;
                }
                return Err(error);
            }
        } else if let Err(error) = unlinkat(opened, name, AtFlags::empty())
            && error != rustix::io::Errno::NOENT
        {
            return Err(error.into());
        }
    }
    if cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let current = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if current.st_dev != identity.st_dev || current.st_ino != identity.st_ino {
        return Err(io::Error::other("directory moved during cleanup"));
    }
    unlinkat(parent, name, AtFlags::REMOVEDIR)?;
    Ok(())
}
