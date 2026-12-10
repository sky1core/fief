use super::{
    directory, timestamp,
    tools::{QUERY_TIMEOUT, run, same_file},
};
use crate::file_deletion::remove_open_directory;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, Timespec, Timestamps, UTIME_OMIT, openat, statat,
    unlinkat, utimensat,
};
use std::{
    collections::{HashMap, HashSet},
    ffi::{CStr, CString, OsStr},
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
    process::Command,
    time::SystemTime,
};

const CARGO_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55";
const GO_README: &str = "This directory holds cached build artifacts from the Go build system.";
const CARGO_COMMENT: &str = "# This file is a cache directory tag created by cargo.";
const CARGO_LOCK_NAMES: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];
type AccessTimeFile = fn(&Path, &Metadata) -> bool;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectoryKind {
    Rust,
    GoModules,
    Xcode,
}

#[derive(Debug)]
pub struct DirectoryCache {
    pub kind: DirectoryKind,
    pub path: PathBuf,
    pub project: Option<PathBuf>,
    recorded_use: Option<SystemTime>,
    identity: Metadata,
}

pub struct DirectoryUsage {
    directory: File,
    pub bytes: u64,
    pub last_modified: SystemTime,
    pub last_used: Option<SystemTime>,
}

pub struct DirectoryCleanup {
    cargo: Vec<LockedCargoDirectory>,
}

#[derive(Debug)]
pub struct CacheRemovalError {
    pub freed_bytes: Option<u64>,
    pub error: io::Error,
}

impl From<io::Error> for CacheRemovalError {
    fn from(error: io::Error) -> Self {
        Self {
            freed_bytes: None,
            error,
        }
    }
}

impl DirectoryCache {
    pub fn identify(kind: DirectoryKind, path: &Path) -> Option<Self> {
        if directory(path)? != path {
            return None;
        }
        let identity = fs::symlink_metadata(path).ok()?;
        if !identity.is_dir() {
            return None;
        }
        let (project, recorded_use) = match kind {
            DirectoryKind::Rust if cargo_tag(path) => (
                path.parent().and_then(cargo_project).map(Path::to_owned),
                None,
            ),
            DirectoryKind::Rust => return None,
            DirectoryKind::GoModules if go_module_downloads(path) => (None, None),
            DirectoryKind::GoModules => return None,
            DirectoryKind::Xcode => {
                let (workspace, used) = xcode_info(path)?;
                (Some(workspace), Some(used))
            }
        };
        Some(Self {
            kind,
            path: path.to_owned(),
            project,
            recorded_use,
            identity,
        })
    }

    pub fn measure(&self, mut include: impl FnMut(SystemTime) -> bool) -> Option<DirectoryUsage> {
        let access_time_file: Option<AccessTimeFile> = match self.kind {
            DirectoryKind::Rust => Some(cargo_access_file),
            DirectoryKind::GoModules => Some(go_module_access_file),
            DirectoryKind::Xcode => None,
        };
        if access_time_file.is_some() && !tracks_access_time(&self.path) {
            return None;
        }
        let directory = open_directory(&self.path).ok()?;
        let metadata = directory.metadata().ok()?;
        let modified = metadata.modified().ok()?;
        if !same_file(&self.identity, &metadata)
            || self.path.canonicalize().ok()? != self.path
            || (access_time_file.is_none() && !include(modified))
            || self.recorded_use.is_some_and(|time| !include(time))
        {
            return None;
        }
        if self.kind == DirectoryKind::GoModules && !go_module_layout(&self.path) {
            return None;
        }
        let mut summary = DirectorySummary::new(&metadata).ok()?;
        summary
            .walk(
                &self.path,
                &self.path,
                &WalkOptions {
                    access_time_file,
                    cargo: self.kind == DirectoryKind::Rust,
                    device: metadata.dev(),
                },
                0,
                false,
                &mut include,
            )
            .ok()??;
        if summary.in_use
            || summary.recently_modified
            || !include(modified)
            || summary
                .last_access_file_change
                .is_some_and(|time| !include(time))
        {
            return None;
        }
        let last_used = match self.kind {
            DirectoryKind::Rust | DirectoryKind::GoModules => summary
                .last_access_file_change
                .map(|time| time.max(summary.last_modified)),
            DirectoryKind::Xcode => self
                .recorded_use
                .map(|time| time.max(summary.last_modified)),
        };
        Some(DirectoryUsage {
            directory,
            bytes: summary.bytes,
            last_modified: summary.last_modified,
            last_used,
        })
    }

    pub fn same_directory(&self, other: &Self) -> bool {
        same_file(&self.identity, &other.identity)
    }

    pub fn lock_for_cleanup(&self) -> Option<DirectoryCleanup> {
        let cargo = match self.kind {
            DirectoryKind::Rust => cargo_locks(&self.path).ok()??,
            _ => Vec::new(),
        };
        Some(DirectoryCleanup { cargo })
    }

    pub fn remove_tree(
        &self,
        usage: &DirectoryUsage,
        mut cleanup: DirectoryCleanup,
        mut include: impl FnMut(SystemTime) -> bool,
        still_unused: impl FnOnce() -> io::Result<bool>,
    ) -> Result<Option<u64>, CacheRemovalError> {
        let measured = usage.directory.metadata()?;
        if self.kind == DirectoryKind::GoModules || !same_file(&self.identity, &measured) {
            return Ok(None);
        }
        if self.kind == DirectoryKind::Rust {
            if current_entry(&self.path, &measured).is_none() {
                return Ok(None);
            }
            let Some(current) = self.measure(include) else {
                return Ok(None);
            };
            if current.bytes == 0
                || !cargo_cleanup_still_current(&self.path, &cleanup.cargo)?
                || !still_unused()?
            {
                return Ok(None);
            }
            return remove_cargo_artifacts(&mut cleanup.cargo);
        }
        remove_checked_directory(&self.path, &measured, usage.bytes, |meta| {
            meta.modified().is_ok_and(&mut include)
        })
    }

    pub(super) fn current_go_module_path(&self) -> Option<&Path> {
        (self.kind == DirectoryKind::GoModules)
            .then(|| current_entry(&self.path, &self.identity).map(|_| self.path.as_path()))?
    }
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn current_entry(path: &Path, expected: &Metadata) -> Option<Metadata> {
    let current = fs::symlink_metadata(path).ok()?;
    (same_file(expected, &current)
        && current.file_type() == expected.file_type()
        && path.canonicalize().ok()?.as_path() == path)
        .then_some(current)
}

fn remove_checked_directory(
    path: &Path,
    expected: &Metadata,
    measured_bytes: u64,
    include: impl FnOnce(&Metadata) -> bool,
) -> Result<Option<u64>, CacheRemovalError> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("cache has no directory name"))?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("cache has no parent directory"))?;
    if parent.canonicalize()?.as_path() != parent {
        return Ok(None);
    }
    let parent_fd = open_directory(parent)?;
    let hidden_name = format!(".fief-cache-{}", uuid::Uuid::new_v4());
    let hidden = parent.join(&hidden_name);
    let original_name = CString::new(name.as_bytes()).map_err(io::Error::from)?;
    let hidden_name = CString::new(hidden_name).map_err(io::Error::from)?;
    match rename_exclusive(&parent_fd, &original_name, &hidden_name) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let restore = || {
        rename_exclusive(&parent_fd, &hidden_name, &original_name).map_err(|error| {
            io::Error::other(format!("could not restore {}: {error}", hidden.display()))
        })
    };
    let opened = openat(
        &parent_fd,
        hidden_name.as_c_str(),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()
    .map(File::from);
    let Some(opened) = opened.filter(|file| {
        file.metadata()
            .is_ok_and(|meta| meta.is_dir() && same_file(expected, &meta) && include(&meta))
    }) else {
        restore()?;
        return Ok(None);
    };
    match remove_open_directory(&parent_fd, &hidden_name, &opened, &|| false) {
        Ok(()) => Ok(Some(measured_bytes)),
        Err(error) => {
            restore().map_err(|restore| io::Error::other(format!("{error}. {restore}")))?;
            let remaining = restored_directory_bytes(path, expected).map_err(|measure| {
                io::Error::other(format!(
                    "{error}. Could not measure the restored directory: {measure}"
                ))
            })?;
            let freed = measured_bytes.saturating_sub(remaining);
            Err(CacheRemovalError {
                freed_bytes: (freed > 0).then_some(freed),
                error,
            })
        }
    }
}

fn restored_directory_bytes(path: &Path, expected: &Metadata) -> io::Result<u64> {
    let metadata = current_entry(path, expected)
        .ok_or_else(|| io::Error::other("cache directory changed after restoration"))?;
    let mut summary = DirectorySummary::new(&metadata)?;
    summary.walk(
        path,
        path,
        &WalkOptions {
            access_time_file: None,
            cargo: false,
            device: metadata.dev(),
        },
        0,
        false,
        &mut |_| true,
    )?;
    Ok(summary.bytes)
}

fn rename_exclusive(parent: &File, from: &CString, to: &CString) -> io::Result<()> {
    let fd = parent.as_raw_fd();
    #[cfg(target_os = "macos")]
    let result =
        unsafe { libc::renameatx_np(fd, from.as_ptr(), fd, to.as_ptr(), libc::RENAME_EXCL) };
    #[cfg(target_os = "linux")]
    let result =
        unsafe { libc::renameat2(fd, from.as_ptr(), fd, to.as_ptr(), libc::RENAME_NOREPLACE) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

struct DirectorySummary {
    bytes: u64,
    last_modified: SystemTime,
    last_access_file_change: Option<SystemTime>,
    in_use: bool,
    recently_modified: bool,
    hardlinks: HashSet<(u64, u64)>,
}

struct WalkOptions {
    access_time_file: Option<AccessTimeFile>,
    cargo: bool,
    device: u64,
}

impl DirectorySummary {
    fn new(metadata: &Metadata) -> io::Result<Self> {
        Ok(Self {
            bytes: 0,
            last_modified: metadata.modified()?,
            last_access_file_change: None,
            in_use: false,
            recently_modified: false,
            hardlinks: HashSet::new(),
        })
    }

    fn walk(
        &mut self,
        root: &Path,
        path: &Path,
        options: &WalkOptions,
        depth: usize,
        in_profile: bool,
        include: &mut impl FnMut(SystemTime) -> bool,
    ) -> io::Result<Option<()>> {
        let mut entries = fs::read_dir(path)?;
        let mut prefix = Vec::new();
        let shared = options.cargo && depth == 2 && cargo_shared_subdirectory(root, path);
        let mut in_profile = in_profile && !shared;
        if options.cargo && !in_profile && !shared && matches!(depth, 1 | 2) {
            for entry in entries.by_ref() {
                let entry = entry?;
                let name = entry.file_name();
                if matches!(name.as_bytes(), b".cargo-lock" | b".cargo-build-lock") {
                    if !entry.file_type()?.is_file() {
                        return Err(io::Error::other("invalid Cargo lock file"));
                    }
                    in_profile = true;
                }
                prefix.push(Ok(entry));
                if in_profile {
                    break;
                }
            }
        }
        for entry in prefix.into_iter().chain(entries) {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.dev() != options.device {
                return Err(io::Error::other("nested filesystem"));
            }
            let modified = meta.modified()?;
            if !include(modified) {
                if options.access_time_file.is_none() {
                    return Ok(None);
                }
                self.recently_modified = true;
            }
            self.last_modified = self.last_modified.max(modified);
            let path = entry.path();
            if meta.is_file() {
                if (!options.cargo || (in_profile && !cargo_lock_name(path.file_name().unwrap())))
                    && (meta.nlink() <= 1 || self.hardlinks.insert((meta.dev(), meta.ino())))
                {
                    self.bytes = self.bytes.saturating_add(meta.len());
                }
                if options
                    .access_time_file
                    .is_some_and(|matches| matches(path.strip_prefix(root).unwrap(), &meta))
                {
                    if meta.accessed()? >= modified {
                        self.in_use = true;
                        let _ = reset_access_time(&path, &meta);
                    } else {
                        let changed = i128::from(meta.ctime()) * 1_000_000_000
                            + i128::from(meta.ctime_nsec());
                        let changed = time::OffsetDateTime::from_unix_timestamp_nanos(changed)
                            .map_err(io::Error::other)?;
                        self.last_access_file_change = self
                            .last_access_file_change
                            .max(Some(SystemTime::from(changed)));
                    }
                }
            } else if meta.is_dir() {
                if self
                    .walk(root, &path, options, depth + 1, in_profile, include)?
                    .is_none()
                {
                    return Ok(None);
                }
            } else if !meta.is_symlink() {
                return Err(io::Error::other("unexpected cache entry type"));
            }
        }
        Ok(Some(()))
    }
}

fn reset_access_time(path: &Path, metadata: &Metadata) -> io::Result<()> {
    let seconds = metadata
        .mtime()
        .checked_sub(1)
        .ok_or_else(|| io::Error::other("cache access time underflow"))?;
    utimensat(
        CWD,
        path,
        &Timestamps {
            last_access: Timespec {
                tv_sec: seconds,
                tv_nsec: metadata.mtime_nsec() as _,
            },
            last_modification: Timespec {
                tv_sec: 0,
                tv_nsec: UTIME_OMIT,
            },
        },
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .map_err(Into::into)
}

fn cargo_access_file(path: &Path, metadata: &Metadata) -> bool {
    if metadata.mode() & 0o111 != 0 {
        return true;
    }
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    if name == ".rustc_info.json" {
        return true;
    }
    if name.ends_with(".d") && path.components().count() <= 3
        || name.ends_with(".dylib")
        || name.ends_with(".so")
    {
        return true;
    }
    path.parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        == Some(OsStr::new(".fingerprint"))
        && !name.ends_with(".json")
        && name != "invoked.timestamp"
}

#[cfg(target_os = "macos")]
fn tracks_access_time(path: &Path) -> bool {
    use std::mem::MaybeUninit;

    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return false;
    }
    let stat = unsafe { stat.assume_init() };
    let filesystem = unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) };
    filesystem.to_bytes() == b"apfs" && stat.f_flags & libc::MNT_NOATIME as u32 == 0
}

#[cfg(target_os = "linux")]
fn tracks_access_time(path: &Path) -> bool {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};

    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = MaybeUninit::<libc::statvfs>::uninit();
    unsafe {
        libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) == 0
            && stat.assume_init().f_flag & libc::ST_NOATIME == 0
    }
}

fn cargo_project(folder: &Path) -> Option<&Path> {
    folder
        .ancestors()
        .find(|dir| dir.join("Cargo.toml").is_file())
}

fn cargo_tag(path: &Path) -> bool {
    small_regular_file(&path.join("CACHEDIR.TAG")).is_some_and(|contents| {
        contents.lines().next() == Some(CARGO_TAG)
            && contents.lines().any(|line| line == CARGO_COMMENT)
    })
}

fn small_regular_file(path: &Path) -> Option<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > 1024 {
        return None;
    }
    let mut contents = String::new();
    file.take(1025).read_to_string(&mut contents).ok()?;
    (contents.len() <= 1024).then_some(contents)
}

fn cargo_lock_name(name: &OsStr) -> bool {
    CARGO_LOCK_NAMES.iter().any(|lock| name == OsStr::new(lock))
}

fn cargo_shared_subdirectory(root: &Path, path: &Path) -> bool {
    path.parent().and_then(Path::parent) == Some(root)
        && path.file_name().is_some_and(|name| {
            ["doc", "package", "cargo-timings", "tmp", ".metabuild"]
                .iter()
                .any(|shared| name.as_bytes().eq_ignore_ascii_case(shared.as_bytes()))
        })
}

fn child_directories(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

fn cargo_profile_paths(root: &Path) -> io::Result<HashSet<PathBuf>> {
    let mut profiles = HashSet::new();
    for dir in child_directories(root)? {
        let is_profile = has_cargo_profile_lock(&dir)?;
        for path in child_directories(&dir)? {
            let name = path.file_name().unwrap().as_bytes();
            let artifact_dir = is_profile
                && [".fingerprint", "build", "deps", "examples", "incremental"]
                    .iter()
                    .any(|artifact| name.eq_ignore_ascii_case(artifact.as_bytes()));
            if !artifact_dir
                && !cargo_shared_subdirectory(root, &path)
                && has_cargo_profile_lock(&path)?
            {
                profiles.insert(path);
            }
        }
        if is_profile {
            profiles.insert(dir);
        }
    }
    Ok(profiles)
}

fn has_cargo_profile_lock(path: &Path) -> io::Result<bool> {
    for lock in &CARGO_LOCK_NAMES[..2] {
        match fs::symlink_metadata(path.join(lock)) {
            Ok(metadata) if metadata.is_file() => return Ok(true),
            Ok(_) => return Err(io::Error::other("invalid Cargo lock file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

struct LockedCargoDirectory {
    path: PathBuf,
    directory: File,
    profile: bool,
    keep_children: bool,
    locks: [Option<File>; CARGO_LOCK_NAMES.len()],
}

fn cargo_locks(root: &Path) -> io::Result<Option<Vec<LockedCargoDirectory>>> {
    let profiles = cargo_profile_paths(root)?;
    let mut paths = profiles.clone();
    for profile in &profiles {
        if profile.parent() == Some(root) {
            paths.extend(
                child_directories(profile)?
                    .into_iter()
                    .filter(|path| !cargo_shared_subdirectory(root, path)),
            );
        }
    }
    let mut locked = Vec::new();
    for path in paths {
        let directory = open_directory(&path)?;
        let mut locks: [Option<File>; CARGO_LOCK_NAMES.len()] = Default::default();
        for (lock, name) in std::iter::zip(&mut locks, CARGO_LOCK_NAMES) {
            let file = match openat(&directory, name, cargo_lock_flags(), Mode::empty()) {
                Ok(file) => File::from(file),
                Err(rustix::io::Errno::NOENT) => continue,
                Err(error) => return Err(error.into()),
            };
            if !file.metadata()?.is_file() {
                return Err(io::Error::other("invalid Cargo lock file"));
            }
            if !try_cargo_lock(&file)? {
                return Ok(None);
            }
            *lock = Some(file);
        }
        locked.push(LockedCargoDirectory {
            keep_children: path.parent() == Some(root),
            profile: profiles.contains(&path),
            path,
            directory,
            locks,
        });
    }
    Ok(Some(locked))
}

fn cargo_lock_flags() -> OFlags {
    OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
}

fn try_cargo_lock(file: &File) -> io::Result<bool> {
    use rustix::fs::{FlockOperation, flock};
    match flock(file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn cargo_cleanup_still_current(root: &Path, locked: &[LockedCargoDirectory]) -> io::Result<bool> {
    let profiles = cargo_profile_paths(root)?;
    if profiles.len() != locked.iter().filter(|dir| dir.profile).count() {
        return Ok(false);
    }
    for dir in locked {
        if dir.profile != profiles.contains(&dir.path)
            || current_entry(&dir.path, &dir.directory.metadata()?).is_none()
        {
            return Ok(false);
        }
        for (lock, name) in std::iter::zip(&dir.locks, CARGO_LOCK_NAMES) {
            let path = dir.path.join(name);
            if let Some(file) = lock {
                if current_entry(&path, &file.metadata()?).is_none() {
                    return Ok(false);
                }
            } else {
                match fs::symlink_metadata(path) {
                    Ok(_) => return Ok(false),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
    }
    Ok(true)
}

fn remove_cargo_artifacts(
    locked: &mut [LockedCargoDirectory],
) -> Result<Option<u64>, CacheRemovalError> {
    for dir in locked.iter_mut().filter(|dir| dir.profile) {
        for (lock, name) in std::iter::zip(&mut dir.locks[..2], &CARGO_LOCK_NAMES[..2]) {
            if lock.is_some() {
                continue;
            }
            let file = match openat(
                &dir.directory,
                *name,
                cargo_lock_flags() | OFlags::CREATE | OFlags::EXCL,
                Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP | Mode::ROTH | Mode::WOTH,
            ) {
                Ok(file) => File::from(file),
                Err(rustix::io::Errno::EXIST) => return Ok(None),
                Err(error) => return Err(io::Error::from(error).into()),
            };
            if !try_cargo_lock(&file)? {
                return Ok(None);
            }
            *lock = Some(file);
        }
    }
    let profiles: HashMap<_, _> = locked
        .iter()
        .filter(|dir| dir.profile)
        .map(|dir| (dir.path.as_path(), &dir.directory))
        .collect();
    let mut removed = RemovedCargoFiles::default();
    for dir in locked.iter() {
        let result = if dir.profile {
            removed.unlink(&dir.directory, true, dir.keep_children)
        } else {
            let parent = profiles[dir.path.parent().unwrap()];
            CString::new(dir.path.file_name().unwrap().as_bytes())
                .map_err(io::Error::from)
                .and_then(|name| removed.remove_directory(parent, &name, &dir.directory))
        };
        if let Err(error) = result {
            return Err(CacheRemovalError {
                freed_bytes: (removed.bytes > 0).then_some(removed.bytes),
                error,
            });
        }
    }
    Ok((removed.bytes > 0).then_some(removed.bytes))
}

#[derive(Default)]
struct RemovedCargoFiles {
    bytes: u64,
    hardlinks: HashSet<(rustix::fs::Dev, u64)>,
}

impl RemovedCargoFiles {
    fn remove_directory(&mut self, parent: &File, name: &CStr, opened: &File) -> io::Result<()> {
        let identity = rustix::fs::fstat(opened)?;
        if identity.st_dev != rustix::fs::fstat(parent)?.st_dev {
            return Err(io::Error::other("nested filesystem"));
        }
        let check_entry = || -> io::Result<()> {
            let current = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if current.st_dev != identity.st_dev || current.st_ino != identity.st_ino {
                return Err(io::Error::other("Cargo cache directory changed"));
            }
            Ok(())
        };
        check_entry()?;
        self.unlink(opened, false, false)?;
        check_entry()?;
        unlinkat(parent, name, AtFlags::REMOVEDIR)?;
        Ok(())
    }

    fn unlink(&mut self, dir: &File, keep_locks: bool, keep_children: bool) -> io::Result<()> {
        let device = rustix::fs::fstat(dir)?.st_dev;
        for entry in Dir::read_from(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let lock = cargo_lock_name(OsStr::from_bytes(name.to_bytes()));
            if matches!(name.to_bytes(), b"." | b"..") || (keep_locks && lock) {
                continue;
            }
            let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if stat.st_dev != device {
                return Err(io::Error::other("nested filesystem"));
            }
            if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
                if !keep_children {
                    let child = File::from(openat(
                        dir,
                        name,
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )?);
                    let opened = rustix::fs::fstat(&child)?;
                    if opened.st_dev != device || opened.st_ino != stat.st_ino {
                        return Err(io::Error::other("Cargo cache directory changed"));
                    }
                    self.remove_directory(dir, name, &child)?;
                }
            } else {
                unlinkat(dir, name, AtFlags::empty())?;
                let inode = (device, stat.st_ino);
                if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                    && !lock
                    && !self.hardlinks.contains(&inode)
                {
                    if stat.st_nlink > 1 {
                        self.hardlinks.insert(inode);
                    }
                    self.bytes = self.bytes.saturating_add(stat.st_size as u64);
                }
            }
        }
        Ok(())
    }
}

pub struct RunningCachePrograms(Vec<PathBuf>);

impl RunningCachePrograms {
    pub fn read() -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        let paths = crate::macos_process::executable_paths()
            .ok_or_else(|| io::Error::other("could not list running executables"))?;
        #[cfg(target_os = "linux")]
        let paths = fs::read_dir("/proc")?
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().as_bytes().iter().all(u8::is_ascii_digit))
            .filter_map(|entry| fs::read_link(entry.path().join("exe")).ok())
            .collect();
        Ok(Self(paths))
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.0
    }
}

pub fn rust_caches<'a>(
    roots: impl IntoIterator<Item = &'a Path>,
    max_depth: usize,
    may_enter: impl Fn(&Path) -> bool,
    mut visit: impl FnMut(&Path),
) {
    fn walk(
        path: &Path,
        remaining: usize,
        device: u64,
        seen: &mut HashSet<PathBuf>,
        may_enter: &impl Fn(&Path) -> bool,
        visit: &mut impl FnMut(&Path),
    ) {
        if cargo_tag(path) {
            if seen.insert(path.to_owned()) {
                visit(path);
            }
            return;
        }
        if remaining == 0 {
            return;
        }
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                if !searchable(&entry.file_name()) {
                    continue;
                }
                if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                let path = entry.path();
                if may_enter(&path)
                    && entry
                        .metadata()
                        .is_ok_and(|meta| meta.is_dir() && meta.dev() == device)
                {
                    walk(&path, remaining - 1, device, seen, may_enter, visit);
                }
            }
        }
    }

    let mut seen = HashSet::new();
    for root in roots {
        if !root.is_absolute()
            || root
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            continue;
        }
        let root: PathBuf = root.components().collect();
        let ancestors = root.ancestors().skip(1).collect::<Vec<_>>();
        if !ancestors
            .into_iter()
            .rev()
            .all(|path| fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()))
        {
            continue;
        }
        if let Some(root) = directory(&root)
            && let Ok(metadata) = fs::symlink_metadata(&root)
            && metadata.is_dir()
        {
            walk(
                &root,
                max_depth,
                metadata.dev(),
                &mut seen,
                &may_enter,
                &mut visit,
            );
        }
    }
}

fn searchable(name: &OsStr) -> bool {
    !name.as_encoded_bytes().starts_with(b".") && name != "node_modules"
}

pub fn xcode_caches(home: &Path, mut visit: impl FnMut(&Path)) {
    let Some(root) = directory(&home.join("Library/Developer/Xcode/DerivedData")) else {
        return;
    };
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                visit(&entry.path());
            }
        }
    }
}

fn xcode_info(path: &Path) -> Option<(PathBuf, SystemTime)> {
    let plist = path.join("info.plist");
    let meta = fs::symlink_metadata(&plist).ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    let field = |key, kind| {
        let output = run(
            Command::new("/usr/bin/plutil")
                .args([
                    "-extract", key, "raw", "-expect", kind, "-n", "-o", "-", "--",
                ])
                .arg(&plist),
            QUERY_TIMEOUT,
        )
        .ok()?
        .success()
        .ok()?;
        String::from_utf8(output).ok()
    };
    let workspace = PathBuf::from(field("WorkspacePath", "string")?);
    if !workspace.is_absolute() {
        return None;
    }
    Some((
        workspace,
        timestamp(field("LastAccessedDate", "date")?.trim())?,
    ))
}

fn go_module_downloads(path: &Path) -> bool {
    let download = path.join("cache/download");
    directory(&download).as_deref() == Some(download.as_path())
}

fn go_module_access_file(path: &Path, _: &Metadata) -> bool {
    let extension = path.extension().and_then(OsStr::to_str);
    matches!(extension, Some("mod" | "ziphash"))
        && path
            .parent()
            .and_then(|dir| dir.strip_prefix("cache/download").ok())
            .is_some_and(|dir| {
                dir.ends_with("@v")
                    && dir
                        .parent()
                        .is_some_and(|module| !module.as_os_str().is_empty())
            })
}

fn go_module_layout(path: &Path) -> bool {
    fn is_module_or_namespace(root: &Path, path: &Path) -> Option<()> {
        let name = path.file_name()?.to_str()?;
        if let Some((module, version)) = name.rsplit_once("@v") {
            let download = root
                .join("cache/download")
                .join(path.parent()?.strip_prefix(root).ok()?);
            let hash = download
                .join(module)
                .join("@v")
                .join(format!("v{version}.ziphash"));
            return fs::symlink_metadata(hash).ok()?.is_file().then_some(());
        }
        for entry in fs::read_dir(path).ok()? {
            let entry = entry.ok()?;
            if !entry.file_type().ok()?.is_dir() {
                return None;
            }
            is_module_or_namespace(root, &entry.path())?;
        }
        Some(())
    }
    fs::read_dir(path).is_ok_and(|entries| {
        entries.into_iter().all(|entry| {
            entry.is_ok_and(|entry| {
                entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && (entry.file_name() == "cache"
                        || is_module_or_namespace(path, &entry.path()).is_some())
            })
        })
    })
}

#[derive(Debug)]
pub struct GoBuildCache {
    path: PathBuf,
    identity: Metadata,
}

pub struct GoBuildEntry {
    path: PathBuf,
    identity: Metadata,
}

impl GoBuildEntry {
    pub fn measure(
        &self,
        mut include: impl FnMut(SystemTime) -> bool,
    ) -> io::Result<Option<(u64, SystemTime)>> {
        let modified = self.identity.modified()?;
        if !include(modified) {
            return Ok(None);
        }
        if self.identity.is_file() {
            return Ok(Some((self.identity.len(), modified)));
        }
        let mut summary = DirectorySummary::new(&self.identity)?;
        Ok(summary
            .walk(
                &self.path,
                &self.path,
                &WalkOptions {
                    access_time_file: None,
                    cargo: false,
                    device: self.identity.dev(),
                },
                0,
                false,
                &mut include,
            )?
            .map(|()| (summary.bytes, summary.last_modified)))
    }

    pub fn remove(
        &self,
        measured_bytes: u64,
        include: impl FnOnce(SystemTime) -> bool,
    ) -> Result<Option<u64>, CacheRemovalError> {
        let includes_mtime = |metadata: &Metadata| metadata.modified().is_ok_and(include);
        if self.identity.is_dir() {
            return remove_checked_directory(
                &self.path,
                &self.identity,
                measured_bytes,
                includes_mtime,
            );
        }
        if !current_entry(&self.path, &self.identity)
            .as_ref()
            .is_some_and(includes_mtime)
        {
            return Ok(None);
        }
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(Some(measured_bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

impl GoBuildCache {
    pub fn open(path: &Path) -> Option<Self> {
        let path = directory(path)?;
        let identity = fs::symlink_metadata(&path).ok()?;
        let readme = small_regular_file(&path.join("README"))?;
        (readme.lines().next() == Some(GO_README)).then_some(Self { path, identity })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn visit_entries(
        &self,
        mut visit: impl FnMut(GoBuildEntry) -> io::Result<()>,
    ) -> io::Result<()> {
        if !Self::open(&self.path).is_some_and(|current| {
            current.path == self.path && same_file(&current.identity, &self.identity)
        }) {
            return Ok(());
        }
        for shard in fs::read_dir(&self.path)? {
            let shard = shard?;
            let name = shard.file_name();
            let name = name.as_encoded_bytes();
            if name.len() != 2
                || !lower_hex(name)
                || !shard.file_type()?.is_dir()
                || shard.metadata()?.dev() != self.identity.dev()
            {
                continue;
            }
            let entries = fs::read_dir(shard.path())?.collect::<Vec<_>>();
            for entry in entries {
                let entry = entry?;
                let file = entry.file_name();
                let file = file.as_encoded_bytes();
                if file.len() != 66
                    || !file.starts_with(name)
                    || !lower_hex(&file[..64])
                    || !matches!(&file[64..], b"-a" | b"-d")
                {
                    continue;
                }
                let identity = match entry.metadata() {
                    Ok(identity) => identity,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                if identity.dev() == self.identity.dev()
                    && (identity.is_file() || (identity.is_dir() && &file[64..] == b"-d"))
                {
                    visit(GoBuildEntry {
                        path: entry.path(),
                        identity,
                    })?;
                }
            }
        }
        Ok(())
    }
}

fn lower_hex(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|&byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::FileTimes,
        os::unix::fs::{PermissionsExt, symlink},
        time::Duration,
    };

    fn old_file(path: &Path, contents: &str, old: SystemTime) {
        fs::write(path, contents).unwrap();
        File::open(path)
            .unwrap()
            .set_times(
                FileTimes::new()
                    .set_modified(old)
                    .set_accessed(old - Duration::from_secs(1)),
            )
            .unwrap();
    }

    fn old_directory(path: &Path, old: SystemTime) {
        File::open(path).unwrap().set_modified(old).unwrap();
    }

    #[test]
    fn rust_finds_cargo_marked_roots_only_within_the_search_depth() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let tag = format!("{CARGO_TAG}\n{CARGO_COMMENT}\n");
        for (path, contents) in [
            ("a/target", tag.as_str()),
            ("b/foreign", CARGO_TAG),
            ("c/not-cargo", CARGO_COMMENT),
            (
                "d/wrong-signature",
                "# Wrong signature\n# This file is a cache directory tag created by cargo.",
            ),
            ("d/inside/too-deep", tag.as_str()),
            (".hidden/target", tag.as_str()),
            (".git/target", tag.as_str()),
            ("node_modules/target", tag.as_str()),
        ] {
            let dir = root.join(path);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("CACHEDIR.TAG"), contents).unwrap();
        }
        symlink(root.join("d/inside/too-deep"), root.join("linked")).unwrap();
        fs::create_dir(root.join("link-tag")).unwrap();
        symlink(
            root.join("a/target/CACHEDIR.TAG"),
            root.join("link-tag/CACHEDIR.TAG"),
        )
        .unwrap();
        let mut candidates = Vec::new();
        rust_caches(
            [
                root.clone(),
                root.join("a"),
                root.join("linked"),
                root.join("linked/."),
            ]
            .iter()
            .map(PathBuf::as_path),
            2,
            |_| true,
            |path| candidates.push(path.to_owned()),
        );
        assert_eq!(candidates, [root.join("a/target")]);
    }

    #[test]
    fn rust_fingerprint_access_is_reported_even_when_no_artifact_was_modified() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().canonicalize().unwrap().join("target");
        let fingerprint = target.join("debug/.fingerprint/unit");
        fs::create_dir_all(&fingerprint).unwrap();
        let old = SystemTime::now() - Duration::from_secs(10 * 86_400);
        old_file(
            &target.join("CACHEDIR.TAG"),
            &format!("{CARGO_TAG}\n{CARGO_COMMENT}\n"),
            old,
        );
        let artifact = fingerprint.join("lib-unit");
        old_file(&artifact, "fingerprint", old);
        for dir in [
            &fingerprint,
            &target.join("debug/.fingerprint"),
            &target.join("debug"),
            &target,
        ] {
            old_directory(dir, old);
        }
        let cache = DirectoryCache::identify(DirectoryKind::Rust, &target).unwrap();
        let usage = cache.measure(|_| true).unwrap();
        assert_eq!(usage.last_modified, old);
        assert_eq!(usage.last_used, Some(change_time(&artifact)));
        assert_eq!(
            fs::metadata(&artifact).unwrap().accessed().unwrap(),
            old - Duration::from_secs(1)
        );

        assert_eq!(fs::read(&artifact).unwrap(), b"fingerprint");
        assert!(cache.measure(|_| true).is_none());
        let metadata = fs::metadata(&artifact).unwrap();
        assert_eq!(metadata.modified().unwrap(), old);
        assert_eq!(metadata.accessed().unwrap(), old - Duration::from_secs(1));
        let used = change_time(&artifact);
        assert_eq!(cache.measure(|_| true).unwrap().last_used, Some(used));
        assert!(cache.measure(|time| time < used).is_none());

        let lock_path = target.join("debug/.cargo-lock");
        old_file(&lock_path, "", old);
        let lock = File::open(&lock_path).unwrap();
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        assert!(cache.lock_for_cleanup().is_none());
    }

    fn change_time(path: &Path) -> SystemTime {
        let metadata = fs::metadata(path).unwrap();
        SystemTime::UNIX_EPOCH
            + Duration::new(metadata.ctime() as u64, metadata.ctime_nsec() as u32)
    }

    #[test]
    fn equal_access_and_modification_times_reset_nested_rustc_info() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().canonicalize().unwrap().join("target");
        let info = target.join("rust-analyzer/.rustc_info.json");
        fs::create_dir_all(info.parent().unwrap()).unwrap();
        let old = SystemTime::now() - Duration::from_secs(10 * 86_400);
        old_file(
            &target.join("CACHEDIR.TAG"),
            &format!("{CARGO_TAG}\n{CARGO_COMMENT}\n"),
            old,
        );
        old_file(&info, "{}", old);
        File::open(&info)
            .unwrap()
            .set_times(FileTimes::new().set_accessed(old))
            .unwrap();
        let metadata = fs::metadata(&info).unwrap();
        assert_eq!(metadata.accessed().unwrap(), metadata.modified().unwrap());

        let cache = DirectoryCache::identify(DirectoryKind::Rust, &target).unwrap();
        assert!(cache.measure(|_| true).is_none());
        let metadata = fs::metadata(&info).unwrap();
        assert_eq!(metadata.modified().unwrap(), old);
        assert_eq!(metadata.accessed().unwrap(), old - Duration::from_secs(1));
        assert!(cache.measure(|_| true).is_some());
    }

    #[test]
    fn rust_measurement_resets_all_read_files_in_one_walk() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().canonicalize().unwrap().join("target");
        let nested = target.join("rust-analyzer");
        fs::create_dir_all(&nested).unwrap();
        let old = SystemTime::now() - Duration::from_secs(10 * 86_400);
        old_file(
            &target.join("CACHEDIR.TAG"),
            &format!("{CARGO_TAG}\n{CARGO_COMMENT}\n"),
            old,
        );
        let files = [
            target.join(".rustc_info.json"),
            nested.join(".rustc_info.json"),
            nested.join("libunit.so"),
        ];
        let cache = DirectoryCache::identify(DirectoryKind::Rust, &target).unwrap();
        for file in &files {
            old_file(file, "cached", old);
            assert_eq!(fs::read(file).unwrap(), b"cached");
        }

        assert!(cache.measure(|_| true).is_none());
        for file in &files {
            let metadata = fs::metadata(file).unwrap();
            assert_eq!(metadata.modified().unwrap(), old);
            assert_eq!(metadata.accessed().unwrap(), old - Duration::from_secs(1));
        }
        assert!(cache.measure(|_| true).is_some());
    }

    #[test]
    fn recent_access_to_an_executable_keeps_the_rust_cache() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().canonicalize().unwrap().join("target");
        let old = SystemTime::now() - Duration::from_secs(10 * 86_400);
        for name in [
            "debug/bin",
            "debug/examples/example",
            "debug/deps/test-123",
            "aarch64-apple-darwin/release/build/pkg/hash/out/test-123",
        ] {
            let exe = target.join(name);
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            old_file(
                &target.join("CACHEDIR.TAG"),
                &format!("{CARGO_TAG}\n{CARGO_COMMENT}\n"),
                old,
            );
            old_file(&exe, "executable", old);
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
            for dir in exe
                .parent()
                .unwrap()
                .ancestors()
                .take_while(|p| p.starts_with(&target))
            {
                old_directory(dir, old);
            }
            let cache = DirectoryCache::identify(DirectoryKind::Rust, &target).unwrap();
            assert!(cache.measure(|_| true).is_some());
            assert_eq!(fs::read(&exe).unwrap(), b"executable");
            assert!(cache.measure(|_| true).is_none(), "{name}");
        }
    }

    #[test]
    fn rust_cleanup_leaves_only_cargo_locks_in_profiles() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().canonicalize().unwrap().join("target");
        for profile in ["debug", "aarch64-apple-darwin/release"] {
            for dir in [
                "build/sample/hash/out",
                "examples",
                "incremental/sample/session",
            ] {
                fs::create_dir_all(target.join(profile).join(dir)).unwrap();
            }
            for lock in CARGO_LOCK_NAMES {
                fs::write(target.join(profile).join(lock), "").unwrap();
            }
            fs::write(target.join(profile).join("sample"), "binary").unwrap();
            fs::write(
                target.join(profile).join("build/sample/hash/out/artifact"),
                "build output",
            )
            .unwrap();
        }
        fs::write(target.join("debug/build/.cargo-lock"), "").unwrap();
        fs::write(target.join("debug/build/.cargo-build-lock"), "").unwrap();
        fs::write(
            target.join("CACHEDIR.TAG"),
            format!("{CARGO_TAG}\n{CARGO_COMMENT}\n"),
        )
        .unwrap();
        for doc in ["doc", "aarch64-apple-darwin/doc"] {
            fs::create_dir(target.join(doc)).unwrap();
            fs::write(target.join(doc).join("index.html"), "documentation").unwrap();
        }
        old_file(
            &target.join(".rustc_info.json"),
            "{}",
            SystemTime::now() - Duration::from_secs(1),
        );
        let outside = target.parent().unwrap().join("keep");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("data"), "outside target").unwrap();
        symlink(&outside, target.join("debug/build/link")).unwrap();

        let cache = DirectoryCache::identify(DirectoryKind::Rust, &target).unwrap();
        let cleanup = cache.lock_for_cleanup().unwrap();
        let usage = cache.measure(|_| true).unwrap();
        assert_eq!(
            cache
                .remove_tree(&usage, cleanup, |_| true, || Ok(true))
                .unwrap(),
            Some(36)
        );
        for profile in ["debug", "aarch64-apple-darwin/release"] {
            let remaining: HashSet<_> = fs::read_dir(target.join(profile))
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    assert!(entry.file_type().unwrap().is_file(), "{:?}", entry.path());
                    entry.file_name()
                })
                .collect();
            assert_eq!(remaining, CARGO_LOCK_NAMES.map(Into::into).into());
        }
        for doc in ["doc", "aarch64-apple-darwin/doc"] {
            assert_eq!(
                fs::read_to_string(target.join(doc).join("index.html")).unwrap(),
                "documentation"
            );
        }
        assert_eq!(
            fs::read_to_string(target.join(".rustc_info.json")).unwrap(),
            "{}"
        );
        assert!(target.join("CACHEDIR.TAG").is_file());
        assert_eq!(
            fs::read_to_string(outside.join("data")).unwrap(),
            "outside target"
        );
    }

    #[test]
    fn rust_cleanup_leaves_a_profile_locked_after_preparation() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().canonicalize().unwrap().join("target");
        fs::create_dir_all(target.join("debug")).unwrap();
        fs::write(
            target.join("CACHEDIR.TAG"),
            format!("{CARGO_TAG}\n{CARGO_COMMENT}\n"),
        )
        .unwrap();
        fs::write(target.join("debug/.cargo-lock"), "").unwrap();
        fs::write(target.join("debug/bin"), "cached").unwrap();
        let cache = DirectoryCache::identify(DirectoryKind::Rust, &target).unwrap();
        let cleanup = cache.lock_for_cleanup().unwrap();
        let usage = cache.measure(|_| true).unwrap();

        let new_profile = target.join("aarch64-apple-darwin/release");
        fs::create_dir_all(&new_profile).unwrap();
        let lock_path = new_profile.join(".cargo-build-lock");
        let lock = File::create(&lock_path).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
        assert_eq!(
            cache
                .remove_tree(&usage, cleanup, |_| true, || Ok(true))
                .unwrap(),
            None
        );
        assert!(lock_path.is_file());
        assert!(target.join("debug/bin").is_file());
    }

    #[test]
    fn rust_cleanup_keeps_artifacts_when_the_final_use_check_fails() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().canonicalize().unwrap().join("target");
        fs::create_dir_all(target.join("debug")).unwrap();
        fs::write(
            target.join("CACHEDIR.TAG"),
            format!("{CARGO_TAG}\n{CARGO_COMMENT}\n"),
        )
        .unwrap();
        fs::write(target.join("debug/.cargo-lock"), "").unwrap();
        fs::write(target.join("debug/bin"), "cached").unwrap();
        let cache = DirectoryCache::identify(DirectoryKind::Rust, &target).unwrap();
        let cleanup = cache.lock_for_cleanup().unwrap();
        let usage = cache.measure(|_| true).unwrap();
        let mut checked = false;
        let removed = cache.remove_tree(
            &usage,
            cleanup,
            |_| true,
            || {
                checked = true;
                Ok(false)
            },
        );
        assert_eq!(removed.unwrap(), None);
        assert!(checked);
        assert!(target.join("debug/bin").is_file());
    }

    #[test]
    fn recently_changed_rust_caches_still_reset_read_files() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().canonicalize().unwrap().join("target");
        let profile = target.join("debug");
        fs::create_dir_all(&profile).unwrap();
        let old = SystemTime::now() - Duration::from_secs(10 * 86_400);
        let cutoff = SystemTime::now() - Duration::from_secs(86_400);
        old_file(
            &target.join("CACHEDIR.TAG"),
            &format!("{CARGO_TAG}\n{CARGO_COMMENT}\n"),
            old,
        );
        let program = profile.join("app");
        old_file(&program, "executable", old);
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let cache = DirectoryCache::identify(DirectoryKind::Rust, &target).unwrap();
        for recent in [&target, &profile] {
            for dir in [&profile, &target] {
                old_directory(dir, old);
            }
            File::open(recent)
                .unwrap()
                .set_modified(SystemTime::now())
                .unwrap();
            assert_eq!(fs::read(&program).unwrap(), b"executable");
            assert!(cache.measure(|time| time < cutoff).is_none());
            assert_eq!(
                fs::metadata(&program).unwrap().accessed().unwrap(),
                old - Duration::from_secs(1),
                "{recent:?}"
            );
        }
    }

    #[test]
    fn deletion_restores_a_directory_or_symlink_swapped_in_after_inspection() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let target = root.join("target");
        let original = root.join("original");
        fs::create_dir(&target).unwrap();
        fs::write(
            target.join("CACHEDIR.TAG"),
            format!("{CARGO_TAG}\n{CARGO_COMMENT}\n"),
        )
        .unwrap();
        fs::write(target.join(".rustc_info.json"), "{}").unwrap();
        let identity = fs::symlink_metadata(&target).unwrap();
        let bytes = restored_directory_bytes(&target, &identity).unwrap();
        let remove = || remove_checked_directory(&target, &identity, bytes, |_| true).unwrap();
        fs::rename(&target, &original).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("user.txt"), "keep").unwrap();
        assert_eq!(remove(), None);
        assert_eq!(fs::read_to_string(target.join("user.txt")).unwrap(), "keep");
        assert!(original.join(".rustc_info.json").exists());

        let replacement = root.join("replacement");
        fs::rename(&target, &replacement).unwrap();
        symlink(&replacement, &target).unwrap();
        assert_eq!(remove(), None);
        assert_eq!(fs::read_link(&target).unwrap(), replacement);
        assert!(replacement.join("user.txt").exists());

        fs::remove_file(&target).unwrap();
        fs::rename(&original, &target).unwrap();
        symlink(&replacement, target.join("link")).unwrap();
        assert_eq!(remove(), Some(bytes));
        assert!(!target.exists());
        assert!(replacement.join("user.txt").exists());
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    }

    #[test]
    fn partial_deletion_reports_freed_bytes_and_restores_the_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let target = root.join("target");
        fs::create_dir(&target).unwrap();
        let cutoff = SystemTime::now() - Duration::from_secs(7 * 86_400);
        let old = cutoff - Duration::from_secs(86_400);
        old_file(
            &target.join("CACHEDIR.TAG"),
            &format!("{CARGO_TAG}\n{CARGO_COMMENT}\n"),
            old,
        );
        for name in ["one", "two"] {
            let child = target.join(name);
            fs::create_dir(&child).unwrap();
            old_file(&child.join("artifact"), "artifact", old);
            old_directory(&child, old);
        }
        old_directory(&target, old);
        let directory = open_directory(&target).unwrap();
        let children: Vec<_> = Dir::read_from(&directory)
            .unwrap()
            .filter_map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name().to_bytes();
                matches!(name, b"one" | b"two").then(|| target.join(OsStr::from_bytes(name)))
            })
            .collect();
        let [first, blocked] = children.as_slice() else {
            panic!("expected two cache subdirectories");
        };
        let blocked_dir = File::open(blocked).unwrap();
        let permissions = blocked_dir.metadata().unwrap().permissions();
        let cache = DirectoryCache::identify(DirectoryKind::Rust, &target).unwrap();
        let identity = fs::symlink_metadata(&target).unwrap();
        let bytes = restored_directory_bytes(&target, &identity).unwrap();
        blocked_dir
            .set_permissions(fs::Permissions::from_mode(0o555))
            .unwrap();
        let removed = remove_checked_directory(&target, &identity, bytes, |meta| {
            meta.modified().unwrap() < cutoff
        });
        blocked_dir.set_permissions(permissions).unwrap();

        let error = removed.unwrap_err();
        assert_eq!(error.error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert!(!first.exists());
        assert!(blocked.join("artifact").is_file());
        assert!(cache.measure(|time| time < cutoff).is_none());
        let remaining = restored_directory_bytes(&target, &identity).unwrap();
        let freed = error.freed_bytes.unwrap();
        assert!(freed > 0 && freed < bytes);
        assert_eq!(freed, bytes - remaining);
    }

    #[test]
    fn go_module_cache_uses_mod_and_ziphash_timestamps() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let download = root.join("cache/download");
        let versions = download.join("example.org/lib/@v");
        fs::create_dir_all(&versions).unwrap();
        let old = SystemTime::now() - Duration::from_secs(10 * 86_400);
        let module = versions.join("v1.0.0.mod");
        old_file(&module, "module example.org/lib", old);
        let ziphash = versions.join("v1.0.0.ziphash");
        old_file(&ziphash, "h1:hash", old);
        for path in [
            versions.join("v1.0.0.zip"),
            download.join("other.mod"),
            download.join("other.ziphash"),
            download.join("@v/invalid.mod"),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            old_file(&path, "ignored for access time", old);
            File::open(&path)
                .unwrap()
                .set_times(FileTimes::new().set_accessed(old))
                .unwrap();
        }
        for dir in [
            &versions,
            &download.join("example.org/lib"),
            &download.join("example.org"),
            &download.join("@v"),
            &download,
            &root.join("cache"),
            &root,
        ] {
            old_directory(dir, old);
        }
        let cache = DirectoryCache::identify(DirectoryKind::GoModules, &root).unwrap();
        let newest_use = || change_time(&module).max(change_time(&ziphash));
        assert_eq!(
            cache.measure(|_| true).unwrap().last_used,
            Some(newest_use())
        );
        assert_eq!(fs::read(&module).unwrap(), b"module example.org/lib");
        assert_eq!(fs::read(&ziphash).unwrap(), b"h1:hash");
        assert!(cache.measure(|_| true).is_none());
        for file in [&module, &ziphash] {
            let metadata = fs::metadata(file).unwrap();
            assert_eq!(metadata.modified().unwrap(), old);
            assert_eq!(metadata.accessed().unwrap(), old - Duration::from_secs(1));
        }
        assert_eq!(
            cache.measure(|_| true).unwrap().last_used,
            Some(newest_use())
        );

        let modified = newest_use() + Duration::from_secs(1);
        File::open(versions.join("v1.0.0.zip"))
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let usage = cache.measure(|_| true).unwrap();
        assert_eq!(usage.last_modified, modified);
        assert_eq!(usage.last_used, Some(modified));
        assert!(cache.measure(|time| time < modified).is_none());
    }

    #[test]
    fn go_build_entries_include_executable_directories_and_exclude_unrelated_paths() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap();
        fs::write(path.join("README"), GO_README).unwrap();
        let shard = path.join("aa");
        fs::create_dir(&shard).unwrap();
        let old = SystemTime::now() - Duration::from_secs(10 * 86_400);
        let cutoff = old + Duration::from_secs(3 * 86_400);
        let cache_path =
            |byte: &str, suffix: &str| shard.join(format!("aa{}{suffix}", byte.repeat(62)));
        let stale = cache_path("1", "-a");
        let fresh_executable = cache_path("2", "-d");
        let link = cache_path("3", "-d");
        let stale_executable = cache_path("4", "-d");
        let unrelated = shard.join("project.go");
        old_file(&stale, "stale", old);
        old_file(&unrelated, "source", old);
        symlink(&unrelated, &link).unwrap();
        for (dir, used) in [(&fresh_executable, cutoff), (&stale_executable, old)] {
            fs::create_dir(dir).unwrap();
            old_file(&dir.join("program"), "executable", old);
            old_directory(dir, used);
        }
        let cache = GoBuildCache::open(&path).unwrap();
        let mut measured = 0;
        cache
            .visit_entries(|entry| {
                if let Some((bytes, used)) = entry.measure(|time| time < cutoff)? {
                    assert_eq!(used, old);
                    measured += bytes;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(measured, 15);
        assert!(stale.exists() && stale_executable.exists());

        let mut deleted = 0;
        cache
            .visit_entries(|entry| {
                if let Some((bytes, _)) = entry.measure(|time| time < cutoff)?
                    && let Some(freed) = entry.remove(bytes, |time| time < cutoff).unwrap()
                {
                    deleted += freed;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(deleted, measured);
        assert!(!stale.exists() && !stale_executable.exists());
        assert!(fresh_executable.join("program").exists());
        assert!(unrelated.exists());
        assert!(link.is_symlink());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn xcode_uses_the_plist_date_and_workspace_instead_of_directory_access_time() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let path = root.join("DerivedData");
        fs::create_dir(&path).unwrap();
        let actual_workspace = root.join("Project.xcworkspace");
        fs::create_dir(&actual_workspace).unwrap();
        let workspace = root.join("Example.xcworkspace");
        symlink(&actual_workspace, &workspace).unwrap();
        let plist = path.join("info.plist");
        let date = timestamp("2025-01-01T12:00:00Z").unwrap();
        let old = date - Duration::from_secs(1);
        let contents = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>LastAccessedDate</key><date>2025-01-01T12:00:00Z</date>
<key>WorkspacePath</key><string>{}</string>
</dict></plist>"#,
            workspace
                .to_str()
                .unwrap()
                .replace('&', "&amp;")
                .replace('<', "&lt;")
        );
        old_file(&plist, &contents, old);
        old_directory(&path, old);
        let cache = DirectoryCache::identify(DirectoryKind::Xcode, &path).unwrap();
        let mut visited = 0;
        assert!(
            cache
                .measure(|time| {
                    visited += 1;
                    time < date
                })
                .is_none()
        );
        assert_eq!(visited, 2);
        assert_eq!(cache.measure(|_| true).unwrap().last_used, Some(date));
        assert_eq!(cache.project, Some(workspace));
    }
}
