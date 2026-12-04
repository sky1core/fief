use crate::file_deletion::remove_open_directory;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, RenameFlags, Stat, openat, renameat_with, statat,
    unlinkat,
};
use std::{
    ffi::{CStr, CString, OsStr},
    fs::File,
    io,
    mem::{MaybeUninit, size_of},
    os::{
        fd::{AsFd, AsRawFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const SEARCH_DIRECTORY: OFlags = OFlags::from_bits_retain(libc::O_SEARCH as u32)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[derive(Default, PartialEq, Eq)]
pub struct TrashReport {
    pub full_disk_access_denied: bool,
    pub deletion_errors: Vec<String>,
    pub scan_error: Option<String>,
}

impl TrashReport {
    fn record_read_error(&mut self, error: io::Error) {
        match error.raw_os_error() {
            Some(libc::EPERM) => self.full_disk_access_denied = true,
            _ if error.kind() == io::ErrorKind::NotFound => {}
            _ => {
                self.scan_error.get_or_insert_with(|| error.to_string());
            }
        }
    }
}

pub fn empty_trash(
    home: &Path,
    mut is_due: impl FnMut(SystemTime) -> bool,
    cancelled: impl Fn() -> bool,
) -> TrashReport {
    let mut report = TrashReport::default();
    let mounts = match mount_table() {
        Ok(mounts) => mounts,
        Err(error) => {
            report.scan_error = Some(error.to_string());
            return report;
        }
    };
    let home_volume = mounts
        .iter()
        .filter(|mount| home.starts_with(mount_path(mount)))
        .max_by_key(|mount| mount_path(mount).as_os_str().len());
    let uid = CString::new(unsafe { libc::getuid() }.to_string()).unwrap();
    if !cancelled() && home_volume.is_some_and(is_local) {
        let result = (|| {
            let home = File::from(openat(CWD, home, SEARCH_DIRECTORY, Mode::empty())?);
            if !mounted_at(&home, None)? {
                return Ok(());
            }
            empty_folder(&home, c".Trash", &mut is_due, &cancelled, &mut report)
        })();
        if let Err(error) = result {
            report.record_read_error(error);
        }
    }
    for mount in &mounts {
        if cancelled() {
            break;
        }
        if !is_local(mount) || mount.f_flags & libc::MNT_ROOTFS as u32 != 0 {
            continue;
        }
        let result = (|| {
            let volume = File::from(openat(
                CWD,
                mount_path(mount),
                SEARCH_DIRECTORY,
                Mode::empty(),
            )?);
            if !mounted_at(&volume, Some(mount_path(mount)))? {
                return Ok(());
            }
            let trashes = File::from(openat(
                &volume,
                c".Trashes",
                SEARCH_DIRECTORY,
                Mode::empty(),
            )?);
            if !mounted_at(&trashes, Some(mount_path(mount)))? {
                return Ok(());
            }
            empty_folder(&trashes, &uid, &mut is_due, &cancelled, &mut report)
        })();
        if let Err(error) = result {
            report.record_read_error(error);
        }
    }
    report
}

fn mount_table() -> io::Result<Vec<libc::statfs>> {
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

fn is_local(mount: &libc::statfs) -> bool {
    mount.f_flags & libc::MNT_LOCAL as u32 != 0
}

fn mount_path(mount: &libc::statfs) -> &Path {
    let name = unsafe { CStr::from_ptr(mount.f_mntonname.as_ptr()) };
    Path::new(OsStr::from_bytes(name.to_bytes()))
}

fn mounted_at(folder: &File, mount: Option<&Path>) -> io::Result<bool> {
    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::fstatfs(folder.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stat = unsafe { stat.assume_init() };
    Ok(is_local(&stat) && mount.is_none_or(|mount| mount_path(&stat) == mount))
}

fn empty_folder(
    parent: &File,
    name: &CStr,
    is_due: &mut impl FnMut(SystemTime) -> bool,
    cancelled: &impl Fn() -> bool,
    report: &mut TrashReport,
) -> io::Result<()> {
    if cancelled() {
        return Ok(());
    }
    let folder = File::from(openat(parent, name, DIRECTORY, Mode::empty())?);
    if !mounted_at(&folder, None)? {
        return Ok(());
    }
    let device = rustix::fs::fstat(&folder)?.st_dev;
    if rustix::fs::fstat(parent)?.st_dev != device {
        return Ok(());
    }
    let mut due = Vec::new();
    for entry in Dir::read_from(&folder)? {
        if cancelled() {
            return Ok(());
        }
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b".." | b".DS_Store") {
            continue;
        }
        match entry_added_time(&folder, name) {
            Ok(Some(expected @ (added, _))) if is_due(added) => {
                due.push((name.to_owned(), expected));
            }
            Err(error) => report.record_read_error(error),
            _ => {}
        }
    }
    for (name, expected) in due {
        if cancelled() {
            break;
        }
        if let Err(error) = remove_item(&folder, &name, device, expected) {
            report
                .deletion_errors
                .push(format!("“{}”: {error}", name.to_string_lossy()));
        }
    }
    Ok(())
}

fn remove_item(
    folder: &File,
    name: &CStr,
    device: libc::dev_t,
    expected: (SystemTime, u64),
) -> io::Result<()> {
    if let Some((private_name, current)) = claim_item(folder, name, device, expected)? {
        remove_claimed_item(folder, name, &private_name, current)?;
    }
    Ok(())
}

fn remove_claimed_item(
    folder: &File,
    original: &CStr,
    claimed: &CStr,
    current: Stat,
) -> io::Result<()> {
    if let Err(error) = delete_claimed_item(folder, claimed, current) {
        restore_claimed_name(folder, original, claimed)
            .map_err(|restore_error| io::Error::other(format!("{error}. {restore_error}")))?;
        return Err(error);
    }
    Ok(())
}

fn restore_claimed_name(folder: &File, original: &CStr, claimed: &CStr) -> io::Result<()> {
    renameat_with(folder, claimed, folder, original, RenameFlags::NOREPLACE).map_err(|error| {
        io::Error::other(format!(
            "Could not restore the original name from “{}”: {error}",
            claimed.to_string_lossy()
        ))
    })
}

fn claim_item(
    folder: &File,
    name: &CStr,
    device: libc::dev_t,
    expected: (SystemTime, u64),
) -> io::Result<Option<(CString, Stat)>> {
    let private_name = CString::new(format!(".fief-deleting-{}", uuid::Uuid::new_v4())).unwrap();
    match renameat_with(folder, name, folder, &private_name, RenameFlags::NOREPLACE) {
        Ok(()) => {}
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let attributes = entry_added_time(folder, &private_name);
    if matches!(attributes, Ok(Some(current)) if current == expected)
        && let Ok(current) = statat(folder, &private_name, AtFlags::SYMLINK_NOFOLLOW)
        && current.st_dev == device
        && current.st_ino == expected.1
    {
        return Ok(Some((private_name, current)));
    }
    restore_claimed_name(folder, name, &private_name)?;
    attributes.map(|_| None)
}

fn delete_claimed_item(folder: &File, name: &CStr, current: Stat) -> io::Result<()> {
    if FileType::from_raw_mode(current.st_mode) == FileType::Directory {
        let item = File::from(openat(folder, name, DIRECTORY, Mode::empty())?);
        let opened = rustix::fs::fstat(&item)?;
        if opened.st_ino != current.st_ino || opened.st_dev != current.st_dev {
            return Err(io::Error::other("directory changed during cleanup"));
        }
        remove_open_directory(folder, name, &item, &|| false)?;
    } else {
        unlinkat(folder, name, AtFlags::empty())?;
    }
    Ok(())
}

#[repr(C, packed(4))]
struct AddedAttributes {
    length: u32,
    returned: libc::attribute_set_t,
    inode: u64,
    added: libc::timespec,
}

fn entry_added_time(folder: &impl AsFd, name: &CStr) -> io::Result<Option<(SystemTime, u64)>> {
    let mut query = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS
            | libc::ATTR_CMN_FILEID
            | libc::ATTR_CMN_ADDEDTIME,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut result: AddedAttributes = unsafe { std::mem::zeroed() };
    let status = unsafe {
        libc::getattrlistat(
            folder.as_fd().as_raw_fd(),
            name.as_ptr(),
            (&mut query as *mut libc::attrlist).cast(),
            (&mut result as *mut AddedAttributes).cast(),
            size_of::<AddedAttributes>(),
            (libc::FSOPT_NOFOLLOW | libc::FSOPT_ATTR_CMN_EXTENDED).into(),
        )
    };
    if status != 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::PermissionDenied {
            Err(error)
        } else {
            Ok(None)
        };
    }
    if result.length as usize != size_of::<AddedAttributes>()
        || result.returned.commonattr & query.commonattr != query.commonattr
    {
        return Ok(None);
    }
    Ok(added_time(result.added).map(|time| (time, result.inode)))
}

fn added_time(added: libc::timespec) -> Option<SystemTime> {
    let seconds = added.tv_sec;
    let nanos = u32::try_from(added.tv_nsec).ok()?;
    if nanos >= 1_000_000_000 || (seconds == 0 && nanos == 0) {
        return None;
    }
    let instant = if seconds < 0 {
        UNIX_EPOCH.checked_sub(Duration::from_secs(seconds.unsigned_abs()))?
    } else {
        UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64))?
    };
    instant.checked_add(Duration::from_nanos(nanos.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    fn set_added_time(folder: &File, name: &CStr, seconds: libc::time_t, nanos: libc::c_long) {
        let mut query = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: libc::ATTR_CMN_ADDEDTIME,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        };
        let mut value = libc::timespec {
            tv_sec: seconds,
            tv_nsec: nanos,
        };
        let status = unsafe {
            libc::setattrlistat(
                folder.as_raw_fd(),
                name.as_ptr(),
                (&mut query as *mut libc::attrlist).cast(),
                (&mut value as *mut libc::timespec).cast(),
                size_of::<libc::timespec>(),
                libc::FSOPT_ATTR_CMN_EXTENDED | libc::FSOPT_NOFOLLOW,
            )
        };
        assert_eq!(status, 0, "{}", io::Error::last_os_error());
    }

    fn fixture() -> (tempfile::TempDir, File, File) {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join("Trash")).unwrap();
        let parent = File::open(directory.path()).unwrap();
        let trash = File::open(directory.path().join("Trash")).unwrap();
        (directory, parent, trash)
    }

    fn set_flags(path: &Path, flags: u32) {
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::chflags(path.as_ptr(), flags) }, 0);
    }

    #[test]
    fn eperm_reports_full_disk_access_denial() {
        let mut report = TrashReport::default();
        report.record_read_error(io::Error::from_raw_os_error(libc::EPERM));

        assert!(report.full_disk_access_denied);
        assert!(report.scan_error.is_none());
    }

    #[test]
    fn eacces_reports_a_scan_error() {
        let mut report = TrashReport::default();
        let error = io::Error::from_raw_os_error(libc::EACCES);
        let message = error.to_string();
        report.record_read_error(error);

        assert!(!report.full_disk_access_denied);
        assert_eq!(report.scan_error.as_deref(), Some(message.as_str()));
    }

    #[test]
    fn deletion_failure_restores_a_directory_with_a_locked_child() {
        let (directory, parent, trash) = fixture();
        let path = directory.path().join("Trash");
        fs::create_dir(path.join("item")).unwrap();
        fs::write(path.join("item/locked"), "keep").unwrap();
        set_added_time(&trash, c"item", 1_700_000_000, 0);
        set_flags(&path.join("item/locked"), libc::UF_IMMUTABLE);

        let mut report = TrashReport::default();
        let result = empty_folder(&parent, c"Trash", &mut |_| true, &|| false, &mut report);

        let entries: Vec<_> = fs::read_dir(&path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        for entry in &entries {
            set_flags(&entry.join("locked"), 0);
        }
        assert_eq!(entries, [path.join("item")]);
        assert_eq!(fs::read(path.join("item/locked")).unwrap(), b"keep");
        result.unwrap();
        assert!(!report.full_disk_access_denied);
        assert_eq!(report.deletion_errors.len(), 1);
        assert!(report.deletion_errors[0].contains("“item”"));
    }

    #[test]
    fn deletion_failure_does_not_replace_a_file_at_the_original_name() {
        let (directory, _, trash) = fixture();
        let path = directory.path().join("Trash");
        fs::create_dir(path.join("item")).unwrap();
        fs::write(path.join("item/locked"), "keep").unwrap();
        set_added_time(&trash, c"item", 1_700_000_000, 0);
        let device = rustix::fs::fstat(&trash).unwrap().st_dev;
        let expected = entry_added_time(&trash, c"item").unwrap().unwrap();
        let (claimed, current) = claim_item(&trash, c"item", device, expected)
            .unwrap()
            .unwrap();
        let locked = path
            .join(OsStr::from_bytes(claimed.to_bytes()))
            .join("locked");
        fs::write(path.join("item"), "replacement").unwrap();
        set_flags(&locked, libc::UF_IMMUTABLE);
        let result = remove_claimed_item(&trash, c"item", &claimed, current);
        set_flags(&locked, 0);

        let error = result.unwrap_err().to_string();
        assert!(error.contains(claimed.to_str().unwrap()), "{error}");
        assert_eq!(fs::read(path.join("item")).unwrap(), b"replacement");
        assert_eq!(fs::read(locked).unwrap(), b"keep");
    }

    #[test]
    fn reads_date_added_and_removes_only_due_top_level_entries_without_following_links() {
        let (directory, parent, trash) = fixture();
        let outside = directory.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), "").unwrap();
        let path = directory.path().join("Trash");
        for name in [
            "due",
            "recent",
            "unknown",
            "blocked",
            ".DS_Store",
            ".fief-deleting-interrupted",
        ] {
            fs::write(path.join(name), "").unwrap();
        }
        fs::create_dir(path.join("due-directory")).unwrap();
        fs::create_dir(path.join("recent-directory")).unwrap();
        fs::write(path.join("due-directory/child"), "").unwrap();
        fs::write(path.join("recent-directory/child"), "").unwrap();
        symlink(&outside, path.join("link")).unwrap();
        symlink(&outside, path.join("due-directory/link")).unwrap();
        let recent_directory = File::open(path.join("recent-directory")).unwrap();
        let old = 1_700_000_000;
        for name in [
            c"due",
            c"due-directory",
            c"link",
            c"blocked",
            c".DS_Store",
            c".fief-deleting-interrupted",
        ] {
            set_added_time(&trash, name, old, 123);
        }
        set_added_time(&recent_directory, c"child", old, 123);
        set_added_time(&trash, c"unknown", 0, 0);
        set_added_time(&trash, c"recent", old + 3600, 124);
        set_added_time(&trash, c"recent-directory", old + 3600, 124);

        let added = UNIX_EPOCH + Duration::new(old as u64, 123);
        assert_eq!(entry_added_time(&trash, c"link").unwrap().unwrap().0, added);
        assert_eq!(entry_added_time(&trash, c"due").unwrap().unwrap().0, added);
        assert!(entry_added_time(&trash, c"unknown").unwrap().is_none());
        let blocked = CString::new(path.join("blocked").as_os_str().as_bytes()).unwrap();
        assert_eq!(
            unsafe { libc::chflags(blocked.as_ptr(), libc::UF_IMMUTABLE) },
            0
        );

        let period = Duration::from_secs(3600);
        let now = added + period;
        let mut report = TrashReport::default();
        let result = empty_folder(
            &parent,
            c"Trash",
            &mut |time| time + period <= now,
            &|| false,
            &mut report,
        );
        let stayed = path.join("blocked").exists();
        if stayed {
            assert_eq!(unsafe { libc::chflags(blocked.as_ptr(), 0) }, 0);
        }
        result.unwrap();
        assert!(stayed);
        assert_eq!(report.deletion_errors.len(), 1);
        assert!(report.deletion_errors[0].contains("“blocked”"));
        for name in ["due", "due-directory", "link", ".fief-deleting-interrupted"] {
            assert!(path.join(name).symlink_metadata().is_err(), "{name}");
        }
        for name in ["recent", "recent-directory/child", "unknown", ".DS_Store"] {
            assert!(path.join(name).exists(), "{name}");
        }
        assert!(outside.join("keep").exists());
        empty_folder(
            &parent,
            c"Trash",
            &mut |time| time + period <= now,
            &|| false,
            &mut TrashReport::default(),
        )
        .unwrap();
        assert!(!path.join("blocked").exists());
    }

    #[test]
    fn a_replacement_at_the_original_name_survives_unlink() {
        let (directory, _, trash) = fixture();
        let original = directory.path().join("Trash/item");
        let moved = directory.path().join("moved");
        fs::write(&original, "due").unwrap();
        set_added_time(&trash, c"item", 1_700_000_000, 0);
        let device = rustix::fs::fstat(&trash).unwrap().st_dev;
        let expected = entry_added_time(&trash, c"item").unwrap().unwrap();
        let (private_name, current) = claim_item(&trash, c"item", device, expected)
            .unwrap()
            .unwrap();
        assert_eq!(
            fs::rename(&original, &moved).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        fs::write(&original, "replacement").unwrap();
        delete_claimed_item(&trash, &private_name, current).unwrap();

        assert_eq!(fs::read_to_string(&original).unwrap(), "replacement");
        assert!(!moved.exists());
        assert_eq!(
            fs::read_dir(directory.path().join("Trash"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn a_due_directory_cannot_be_put_back_by_its_original_name_during_recursion() {
        let (directory, _, trash) = fixture();
        let original = directory.path().join("Trash/item");
        let restored = directory.path().join("restored");
        fs::create_dir(&original).unwrap();
        fs::write(original.join("child"), "due child").unwrap();
        set_added_time(&trash, c"item", 1_700_000_000, 0);
        let device = rustix::fs::fstat(&trash).unwrap().st_dev;
        let expected = entry_added_time(&trash, c"item").unwrap().unwrap();
        let (private_name, current) = claim_item(&trash, c"item", device, expected)
            .unwrap()
            .unwrap();
        assert_eq!(
            fs::rename(&original, &restored).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        delete_claimed_item(&trash, &private_name, current).unwrap();
        assert_eq!(
            fs::read_dir(directory.path().join("Trash"))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn an_item_that_changed_after_the_due_check_is_renamed_back() {
        let old = 1_700_000_000;
        for replace in [false, true] {
            let (directory, _, trash) = fixture();
            let path = directory.path().join("Trash");
            let original = path.join("item");
            let moved = directory.path().join("moved");
            fs::write(&original, "original").unwrap();
            set_added_time(&trash, c"item", old, 0);
            let device = rustix::fs::fstat(&trash).unwrap().st_dev;
            let expected = entry_added_time(&trash, c"item").unwrap().unwrap();
            if replace {
                fs::rename(&original, &moved).unwrap();
                fs::write(&original, "replacement").unwrap();
                set_added_time(&trash, c"item", old, 0);
            } else {
                set_added_time(&trash, c"item", old + 1, 0);
            }

            remove_item(&trash, c"item", device, expected).unwrap();

            assert_eq!(
                fs::read_to_string(&original).unwrap(),
                if replace { "replacement" } else { "original" }
            );
            if replace {
                assert_eq!(fs::read_to_string(&moved).unwrap(), "original");
            }
            assert_eq!(fs::read_dir(path).unwrap().count(), 1);
        }
    }

    #[test]
    fn unreadable_trash_is_reported_and_left_intact() {
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("directory permissions cannot deny the root account");
            return;
        }
        let (directory, parent, trash) = fixture();
        let path = directory.path().join("Trash");
        fs::write(path.join("keep"), "").unwrap();
        set_added_time(&trash, c"keep", 1_700_000_000, 0);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        let denied = empty_folder(
            &parent,
            c"Trash",
            &mut |_| true,
            &|| false,
            &mut TrashReport::default(),
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let error = denied.unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EACCES));
        let message = error.to_string();
        let mut report = TrashReport::default();
        report.record_read_error(error);
        assert!(!report.full_disk_access_denied);
        assert_eq!(report.scan_error.as_deref(), Some(message.as_str()));
        assert!(path.join("keep").exists());
    }

    #[test]
    fn denied_date_added_is_reported() {
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("directory permissions cannot deny the root account");
            return;
        }
        let (directory, parent, trash) = fixture();
        let path = directory.path().join("Trash");
        for (name, file) in [("first", c"first"), ("second", c"second")] {
            fs::write(path.join(name), "").unwrap();
            set_added_time(&trash, file, 1_700_000_000, 0);
        }
        let mut dates_read = 0;
        let mut report = TrashReport::default();
        let result = empty_folder(
            &parent,
            c"Trash",
            &mut |_| {
                dates_read += 1;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
                true
            },
            &|| false,
            &mut report,
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();

        assert_eq!(dates_read, 1);
        result.unwrap();
        assert!(!report.full_disk_access_denied);
        assert_eq!(
            report.scan_error,
            Some(io::Error::from_raw_os_error(libc::EACCES).to_string())
        );
        assert!(path.join("first").exists());
        assert!(path.join("second").exists());
    }
}
