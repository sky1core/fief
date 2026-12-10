use std::{
    ffi::{CStr, OsStr},
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

pub fn mount_points() -> io::Result<Vec<PathBuf>> {
    Ok(mount_table()?
        .iter()
        .map(|mount| mount_path(mount).to_owned())
        .collect())
}

pub(crate) fn mount_table() -> io::Result<Vec<libc::statfs>> {
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut capacity = count as usize + 1;
    loop {
        let mut mounts = vec![unsafe { std::mem::zeroed::<libc::statfs>() }; capacity];
        let size =
            i32::try_from(size_of::<libc::statfs>() * mounts.len()).map_err(io::Error::other)?;
        let count = unsafe { libc::getfsstat(mounts.as_mut_ptr(), size, libc::MNT_NOWAIT) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        if (count as usize) < mounts.len() {
            mounts.truncate(count as usize);
            return Ok(mounts);
        }
        capacity *= 2;
    }
}

pub(crate) fn mount_path(mount: &libc::statfs) -> &Path {
    let name = unsafe { CStr::from_ptr(mount.f_mntonname.as_ptr()) };
    Path::new(OsStr::from_bytes(name.to_bytes()))
}
