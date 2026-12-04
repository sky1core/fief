use super::{
    directory, timestamp,
    tools::{QUERY_TIMEOUT, run, same_file},
};
use crate::file_deletion::remove_open_directory;
#[cfg(test)]
use rustix::fs::Dir;
use rustix::fs::{Mode, OFlags, openat};
use std::{
    collections::HashSet,
    ffi::{CString, OsStr},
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
        let access_time_file: Option<fn(&Path) -> bool> = match self.kind {
            DirectoryKind::Rust => Some(cargo_access_file),
            DirectoryKind::GoModules => Some(go_module_access_file),
            DirectoryKind::Xcode => None,
        };
        if access_time_file.is_some() && !tracks_access_time(&self.path) {
            return None;
        }
        let directory = open_directory(&self.path).ok()?;
        let metadata = directory.metadata().ok()?;
        if !same_file(&self.identity, &metadata)
            || self.path.canonicalize().ok()? != self.path
            || !include(metadata.modified().ok()?)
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
                access_time_file,
                metadata.dev(),
                &mut include,
            )
            .ok()??;
        let last_used = match self.kind {
            DirectoryKind::GoModules => summary.last_used,
            DirectoryKind::Rust => summary
                .last_used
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

    pub fn lock_for_cleanup(&self) -> Option<Vec<File>> {
        match self.kind {
            DirectoryKind::Rust => cargo_locks(&self.path),
            _ => Some(Vec::new()),
        }
    }

    pub fn remove_tree(
        &self,
        usage: &DirectoryUsage,
        include: impl FnOnce(SystemTime) -> bool,
    ) -> Result<Option<u64>, CacheRemovalError> {
        let measured = usage.directory.metadata()?;
        if self.kind == DirectoryKind::GoModules || !same_file(&self.identity, &measured) {
            return Ok(None);
        }
        remove_checked_directory(&self.path, &measured, usage.bytes, |meta| {
            meta.modified().is_ok_and(include)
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
    summary.walk(path, path, None, metadata.dev(), &mut |_| true)?;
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
    last_used: Option<SystemTime>,
    hardlinks: HashSet<(u64, u64)>,
}

impl DirectorySummary {
    fn new(metadata: &Metadata) -> io::Result<Self> {
        Ok(Self {
            bytes: 0,
            last_modified: metadata.modified()?,
            last_used: None,
            hardlinks: HashSet::new(),
        })
    }

    fn walk(
        &mut self,
        root: &Path,
        path: &Path,
        access_time_file: Option<fn(&Path) -> bool>,
        device: u64,
        include: &mut impl FnMut(SystemTime) -> bool,
    ) -> io::Result<Option<()>> {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.dev() != device {
                return Err(io::Error::other("nested filesystem"));
            }
            let modified = meta.modified()?;
            if !include(modified) {
                return Ok(None);
            }
            self.last_modified = self.last_modified.max(modified);
            let path = entry.path();
            if meta.is_file() {
                if meta.nlink() <= 1 || self.hardlinks.insert((meta.dev(), meta.ino())) {
                    self.bytes = self.bytes.saturating_add(meta.len());
                }
                if access_time_file.is_some_and(|matches| matches(path.strip_prefix(root).unwrap()))
                {
                    let accessed = meta.accessed()?;
                    if !include(accessed) {
                        return Ok(None);
                    }
                    self.last_used = self.last_used.max(Some(accessed.max(modified)));
                }
            } else if meta.is_dir() {
                if self
                    .walk(root, &path, access_time_file, device, include)?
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

fn cargo_access_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    if path == Path::new(".rustc_info.json") {
        return true;
    }
    if name.ends_with(".d") && path.components().count() <= 3 {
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
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};

    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    unsafe {
        libc::statfs(path.as_ptr(), stat.as_mut_ptr()) == 0
            && stat.assume_init().f_flags & libc::MNT_NOATIME as u32 == 0
    }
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

fn cargo_locks(path: &Path) -> Option<Vec<File>> {
    let mut locks = Vec::new();
    for profile in fs::read_dir(path)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
    {
        let profile = profile.path();
        for dir in std::iter::once(profile.clone()).chain(
            fs::read_dir(profile)
                .ok()?
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|entry| entry.path()),
        ) {
            for name in [".cargo-lock", ".cargo-build-lock"] {
                let path = dir.join(name);
                match fs::symlink_metadata(&path) {
                    Ok(meta) if meta.is_file() => {
                        let file = OpenOptions::new()
                            .read(true)
                            .write(true)
                            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                            .open(path)
                            .ok()?;
                        if !same_file(&meta, &file.metadata().ok()?)
                            || unsafe {
                                libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB)
                            } != 0
                        {
                            return None;
                        }
                        locks.push(file);
                    }
                    Ok(_) => return None,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
            }
        }
    }
    Some(locks)
}

pub fn rust_caches(home: &Path, roots: &[PathBuf], max_depth: usize, mut visit: impl FnMut(&Path)) {
    #[cfg(not(target_os = "macos"))]
    let _ = home;
    let mut seen = HashSet::new();
    fn walk(
        #[cfg(target_os = "macos")] home: &Path,
        path: &Path,
        remaining: usize,
        device: u64,
        seen: &mut HashSet<PathBuf>,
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
            #[cfg(target_os = "macos")]
            let home_relative = path.strip_prefix(home).ok();
            for entry in entries.flatten() {
                let name = entry.file_name();
                if !searchable(&name) {
                    continue;
                }
                #[cfg(target_os = "macos")]
                if protected_home_child(home_relative, &name)
                    || protected_subtree_child(home_relative, &name)
                {
                    continue;
                }
                if entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && entry
                        .metadata()
                        .is_ok_and(|meta| meta.is_dir() && meta.dev() == device)
                {
                    walk(
                        #[cfg(target_os = "macos")]
                        home,
                        &entry.path(),
                        remaining - 1,
                        device,
                        seen,
                        visit,
                    );
                }
            }
        }
    }
    for root in roots {
        #[cfg(target_os = "macos")]
        if within_protected_subtree(home, root) {
            continue;
        }
        if !root
            .ancestors()
            .skip(1)
            .all(|path| fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()))
        {
            continue;
        }
        if let Some(root) = directory(root)
            && let Ok(metadata) = fs::symlink_metadata(&root)
            && metadata.is_dir()
        {
            walk(
                #[cfg(target_os = "macos")]
                home,
                &root,
                max_depth,
                metadata.dev(),
                &mut seen,
                &mut visit,
            );
        }
    }
}

#[cfg(target_os = "macos")]
fn protected_home_child(home_relative: Option<&Path>, name: &OsStr) -> bool {
    home_relative == Some(Path::new(""))
        && [
            "Desktop",
            "Documents",
            "Downloads",
            "Library",
            "Movies",
            "Music",
            "Pictures",
        ]
        .iter()
        .any(|folder| name.eq_ignore_ascii_case(OsStr::new(folder)))
}

#[cfg(target_os = "macos")]
fn protected_subtree_child(home_relative: Option<&Path>, name: &OsStr) -> bool {
    const PHOTOS_SUFFIX: &[u8] = b".photoslibrary";
    name.as_encoded_bytes()
        .last_chunk::<{ PHOTOS_SUFFIX.len() }>()
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(PHOTOS_SUFFIX))
        || home_relative.is_some_and(|parent| {
            let parent = parent.as_os_str();
            (parent.eq_ignore_ascii_case(OsStr::new("Music"))
                && (name.eq_ignore_ascii_case(OsStr::new("Music"))
                    || name.eq_ignore_ascii_case(OsStr::new("iTunes"))))
                || (parent.eq_ignore_ascii_case(OsStr::new("Movies"))
                    && name.eq_ignore_ascii_case(OsStr::new("TV")))
                || (parent.eq_ignore_ascii_case(OsStr::new("Library"))
                    && (name.eq_ignore_ascii_case(OsStr::new("Containers"))
                        || name.eq_ignore_ascii_case(OsStr::new("Group Containers"))))
        })
}

#[cfg(target_os = "macos")]
fn within_protected_subtree(home: &Path, root: &Path) -> bool {
    use std::path::Component;

    let mut parent = PathBuf::new();
    for component in root.components() {
        match component {
            Component::Normal(name)
                if protected_subtree_child(parent.strip_prefix(home).ok(), name) =>
            {
                return true;
            }
            Component::ParentDir => {
                parent.pop();
            }
            _ => parent.push(component),
        }
    }
    false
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

fn go_module_access_file(path: &Path) -> bool {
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
                None,
                self.identity.dev(),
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
            .set_times(FileTimes::new().set_modified(old).set_accessed(old))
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
            &root,
            &[root.clone(), root.join("a"), root.join("linked")],
            2,
            |path| candidates.push(path.to_owned()),
        );
        assert_eq!(candidates, [root.join("a/target")]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rust_scan_keeps_protected_home_folders_and_media_libraries_out_of_search() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let tag = format!("{CARGO_TAG}\n{CARGO_COMMENT}\n");
        for path in [
            "Desktop/target",
            "Documents/z/target",
            "Downloads/target",
            "Library/Containers/x/target",
            "Library/Group Containers/y/target",
            "Library/z/target",
            "Movies/TV/target",
            "Movies/TV/project/target",
            "Music/x/target",
            "Music/Music/target",
            "Music/iTunes/target",
            "Pictures/Photos Library.photoslibrary/target",
            "Pictures/project/target",
            "proj/target",
        ] {
            let target = home.join(path);
            fs::create_dir_all(&target).unwrap();
            fs::write(target.join("CACHEDIR.TAG"), &tag).unwrap();
        }

        for (root, expected) in [
            ("", Some("proj/target")),
            ("Documents", Some("Documents/z/target")),
            ("Documents/z", Some("Documents/z/target")),
            ("Library", Some("Library/z/target")),
            ("Library/Containers/x", None),
            ("Library/Group Containers/y", None),
            ("Music", Some("Music/x/target")),
            ("Music/Music", None),
            ("Music/iTunes", None),
            ("Movies", None),
            ("Movies/TV/project", None),
            ("Pictures", Some("Pictures/project/target")),
            ("Pictures/Photos Library.photoslibrary", None),
        ] {
            let mut candidates = Vec::new();
            rust_caches(&home, &[home.join(root)], 4, |path| {
                candidates.push(path.to_owned())
            });
            assert_eq!(
                candidates,
                expected.map(|path| home.join(path)).as_slice(),
                "{root:?}"
            );
        }
    }

    #[test]
    fn rust_fingerprint_access_is_reported_even_when_no_artifact_was_modified() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().canonicalize().unwrap().join("target");
        let fingerprint = target.join("debug/.fingerprint/unit");
        fs::create_dir_all(&fingerprint).unwrap();
        let old = SystemTime::now() - Duration::from_secs(10 * 86_400);
        let recent = old + Duration::from_secs(3 * 86_400);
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
        assert_eq!(cache.measure(|_| true).unwrap().last_used, Some(old));
        let file = File::open(&artifact).unwrap();
        file.set_times(FileTimes::new().set_accessed(recent))
            .unwrap();
        let usage = cache.measure(|_| true).unwrap();
        assert_eq!(usage.last_modified, old);
        assert_eq!(usage.last_used, Some(recent));
        assert!(cache.measure(|time| time < recent).is_none());

        let lock_path = target.join("debug/.cargo-lock");
        old_file(&lock_path, "", old);
        let lock = File::open(&lock_path).unwrap();
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        assert!(cache.lock_for_cleanup().is_none());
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
        let checked = DirectoryCache::identify(DirectoryKind::Rust, &target).unwrap();
        let usage = checked.measure(|_| true).unwrap();
        fs::rename(&target, &original).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("user.txt"), "keep").unwrap();
        assert_eq!(checked.remove_tree(&usage, |_| true).unwrap(), None);
        assert_eq!(fs::read_to_string(target.join("user.txt")).unwrap(), "keep");
        assert!(original.join(".rustc_info.json").exists());

        let replacement = root.join("replacement");
        fs::rename(&target, &replacement).unwrap();
        symlink(&replacement, &target).unwrap();
        assert_eq!(checked.remove_tree(&usage, |_| true).unwrap(), None);
        assert_eq!(fs::read_link(&target).unwrap(), replacement);
        assert!(replacement.join("user.txt").exists());

        fs::remove_file(&target).unwrap();
        fs::rename(&original, &target).unwrap();
        symlink(&replacement, target.join("link")).unwrap();
        assert_eq!(
            checked.remove_tree(&usage, |_| true).unwrap(),
            Some(usage.bytes)
        );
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
        let usage = cache.measure(|time| time < cutoff).unwrap();
        blocked_dir
            .set_permissions(fs::Permissions::from_mode(0o555))
            .unwrap();
        let removed = cache.remove_tree(&usage, |time| time < cutoff);
        blocked_dir.set_permissions(permissions).unwrap();

        let error = removed.unwrap_err();
        assert_eq!(error.error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert!(!first.exists());
        assert!(blocked.join("artifact").is_file());
        assert!(cache.measure(|time| time < cutoff).is_none());
        let remaining = cache.measure(|_| true).unwrap().bytes;
        let freed = error.freed_bytes.unwrap();
        assert!(freed > 0 && freed < usage.bytes);
        assert_eq!(freed, usage.bytes - remaining);
    }

    #[test]
    fn go_module_cache_uses_mod_and_ziphash_timestamps() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let download = root.join("cache/download");
        let versions = download.join("example.org/lib/@v");
        fs::create_dir_all(&versions).unwrap();
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let newer = old + Duration::from_secs(86_400);
        let cutoff = newer + Duration::from_secs(86_400);
        let unrelated_modified = cutoff - Duration::from_secs(1);
        let first = versions.join("v1.0.0.mod");
        let second = versions.join("v1.1.0.mod");
        for path in [&first, &second] {
            old_file(path, "module example.org/lib", old);
        }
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
                .set_times(FileTimes::new().set_accessed(cutoff))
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
        File::open(versions.join("v1.0.0.zip"))
            .unwrap()
            .set_modified(unrelated_modified)
            .unwrap();
        let ziphash = File::open(ziphash).unwrap();
        ziphash
            .set_times(FileTimes::new().set_accessed(cutoff))
            .unwrap();
        assert_eq!(cache.measure(|_| true).unwrap().last_used, Some(cutoff));
        assert!(cache.measure(|time| time < cutoff).is_none());
        ziphash
            .set_times(FileTimes::new().set_accessed(old))
            .unwrap();

        let first = File::open(first).unwrap();
        let second = File::open(second).unwrap();
        first
            .set_times(FileTimes::new().set_accessed(newer))
            .unwrap();
        let usage = cache.measure(|time| time < cutoff).unwrap();
        assert_eq!(usage.last_modified, unrelated_modified);
        assert_eq!(usage.last_used, Some(newer));

        second
            .set_times(FileTimes::new().set_accessed(cutoff))
            .unwrap();
        assert_eq!(cache.measure(|_| true).unwrap().last_used, Some(cutoff));
        assert!(cache.measure(|time| time < cutoff).is_none());

        second
            .set_times(FileTimes::new().set_accessed(old).set_modified(cutoff))
            .unwrap();
        assert_eq!(cache.measure(|_| true).unwrap().last_used, Some(cutoff));
        assert!(cache.measure(|time| time < cutoff).is_none());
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
