use crate::{file_deletion::remove_writable_directory, macos_mounts::mount_path};
use rustix::fs::{CWD, Mode, OFlags, RenameFlags, fchmod, openat, renameat_with};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, DirBuilder, Metadata},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use uuid::Uuid;

const VOLUME_FOLDER: &str = ".fief-trash";
const PURGING: &str = ".purging";
const META: &str = "meta.json";
const ITEM: &str = "item";
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub struct Filesystem {
    pub mount: PathBuf,
    pub device: u64,
    pub available: u64,
}

fn filesystem(path: &Path) -> io::Result<Filesystem> {
    let stat = rustix::fs::statfs(path)?;
    Ok(Filesystem {
        mount: mount_path(&stat).to_owned(),
        device: fs::metadata(path)?.dev(),
        available: stat.f_bavail.saturating_mul(u64::from(stat.f_bsize)),
    })
}

type FilesystemLookup = Arc<dyn Fn(&Path) -> io::Result<Filesystem> + Send + Sync>;

#[derive(Clone)]
pub struct TrashStores {
    home: PathBuf,
    registry: PathBuf,
    home_store: StoreLocation,
    uid: u32,
    filesystem: FilesystemLookup,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StoreLocation {
    root: PathBuf,
    mount: Option<PathBuf>,
}

impl StoreLocation {
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn mount(&self) -> Option<&Path> {
        self.mount.as_deref()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct EntryMetadata {
    original: PathBuf,
    put_at: SystemTime,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashEntry {
    id: String,
    metadata: EntryMetadata,
    store: StoreLocation,
}

impl TrashEntry {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn original(&self) -> &Path {
        &self.metadata.original
    }

    pub fn put_at(&self) -> SystemTime {
        self.metadata.put_at
    }

    pub fn store(&self) -> &StoreLocation {
        &self.store
    }

    fn directory(&self) -> PathBuf {
        self.store.root.join(&self.id)
    }

    pub fn allocated_size(&self) -> io::Result<u64> {
        let item = self.directory().join(ITEM);
        let device = fs::symlink_metadata(&item)?.dev();
        allocated_size(&item, device)
    }
}

#[derive(Default)]
pub struct StoreListing {
    pub entries: Vec<TrashEntry>,
    pub errors: Vec<String>,
}

impl TrashStores {
    pub fn new(home: PathBuf, state: &Path) -> Self {
        Self::with_filesystem(home, state, filesystem)
    }

    pub fn with_filesystem(
        home: PathBuf,
        state: &Path,
        lookup: impl Fn(&Path) -> io::Result<Filesystem> + Send + Sync + 'static,
    ) -> Self {
        Self {
            home,
            registry: state.join("trash-volumes"),
            home_store: StoreLocation {
                root: state.join("trash"),
                mount: None,
            },
            uid: unsafe { libc::getuid() },
            filesystem: Arc::new(lookup),
        }
    }

    pub fn home_store_path(&self) -> &Path {
        self.home_store.root()
    }

    pub fn locations(&self) -> io::Result<Vec<StoreLocation>> {
        let mut stores = vec![self.home_store.clone()];
        let records = match fs::read_dir(&self.registry) {
            Ok(records) => records,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(stores),
            Err(error) => return Err(at(&self.registry, error)),
        };
        let mut pending = vec![records];
        while let Some(records) = pending.pop() {
            for record in records {
                let record = record?;
                if record.file_name().as_encoded_bytes().starts_with(b".") {
                    continue;
                }
                let kind = record.file_type()?;
                if kind.is_dir() {
                    pending.push(fs::read_dir(record.path())?);
                } else if kind.is_file() && record.file_name() == "mount" {
                    let mount = PathBuf::from(fs::read_to_string(record.path())?);
                    if !mount.is_absolute() || mount.parent().is_none() {
                        return Err(invalid(format!(
                            "invalid mount path in {}",
                            record.path().display()
                        )));
                    }
                    stores.push(self.volume_store(mount));
                }
            }
        }
        stores[1..].sort_unstable_by(|a, b| a.root.cmp(&b.root));
        stores.dedup();
        Ok(stores)
    }

    fn volume_store(&self, mount: PathBuf) -> StoreLocation {
        StoreLocation {
            root: mount.join(VOLUME_FOLDER).join(self.uid.to_string()),
            mount: Some(mount),
        }
    }

    fn register(&self, mount: &Path) -> io::Result<()> {
        let path = path_text(mount)?;
        let encoded: String = path.bytes().map(|byte| format!("{byte:02x}")).collect();
        let mut folder = self.registry.clone();
        for chunk in encoded.as_bytes().chunks(200) {
            folder.push(str::from_utf8(chunk).expect("hex encoding is ASCII"));
        }
        fs::create_dir_all(&folder).map_err(|error| at(&folder, error))?;
        let destination = folder.join("mount");
        match fs::read_to_string(&destination) {
            Ok(existing) => return check_registration(&destination, &existing, path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(at(&destination, error)),
        }
        let mut record = tempfile::Builder::new().prefix(".").tempfile_in(&folder)?;
        record.write_all(path.as_bytes())?;
        match record.persist_noclobber(&destination) {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                check_registration(&destination, &fs::read_to_string(&destination)?, path)
            }
            Err(error) => Err(at(&destination, error.error)),
        }
    }

    pub fn put(&self, path: &Path, cwd: &Path, now: SystemTime) -> io::Result<TrashEntry> {
        let text = path_text(path)?;
        if text.is_empty() {
            return Err(invalid("refusing to put an empty path"));
        }
        let leaf = text.trim_end_matches('/').rsplit('/').next();
        if matches!(leaf, Some("." | "..")) {
            return Err(invalid("refusing to put '.' or '..'"));
        }
        let absolute = cwd.join(path);
        let leaf = absolute
            .file_name()
            .ok_or_else(|| invalid("a disk root cannot be put"))?;
        let parent = absolute
            .parent()
            .expect("absolute file has a parent")
            .canonicalize()?;
        let original = parent.join(leaf);
        path_text(&original)?;
        let source = fs::symlink_metadata(&original)?;
        let parent_fs = (self.filesystem)(&parent)?;
        if source.dev() != fs::metadata(&parent)?.dev()
            || (source.is_dir()
                && ((self.filesystem)(&original)?.mount != parent_fs.mount
                    || same_file(&source, &parent_fs.mount)?))
        {
            return Err(invalid("a mount point cannot be put"));
        }
        if source.is_dir() && same_file(&source, &self.home)? {
            return Err(invalid("the account home cannot be put"));
        }
        if paths_overlap(&original, &self.registry) {
            return Err(invalid("the path overlaps the volume registry"));
        }
        match self.registry.canonicalize() {
            Ok(registry) if paths_overlap(&original, &registry) => {
                return Err(invalid("the path overlaps the volume registry"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(at(&self.registry, error)),
        }
        if source.is_dir() {
            for ancestor in self
                .home_store
                .root
                .ancestors()
                .take_while(|path| path.starts_with(&self.home))
            {
                if same_file(&source, ancestor)? {
                    return Err(invalid("the path overlaps the home trash store"));
                }
            }
        }
        for ancestor in original.ancestors().skip(1) {
            if same_file(&fs::metadata(ancestor)?, &self.home_store.root)? {
                return Err(invalid("the path is inside the home trash store"));
            }
            if ancestor == parent_fs.mount {
                break;
            }
        }

        let mut protected = self.locations()?;
        protected.push(self.volume_store(parent_fs.mount.clone()));
        for store in protected {
            let root = match &store.mount {
                Some(_) => store.root.parent().expect("volume trash parent"),
                None => &store.root,
            };
            if paths_overlap(&original, root) {
                return Err(invalid("the path overlaps a Fief trash store"));
            }
        }

        let home_device = match (self.filesystem)(&self.home_store.root) {
            Ok(home) => home.device,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                (self.filesystem)(&self.home)?.device
            }
            Err(error) => return Err(at(&self.home_store.root, error)),
        };
        let store = if parent_fs.device == home_device {
            let root = &self.home_store.root;
            fs::create_dir_all(root.parent().expect("state directory"))?;
            ensure_directory(root, 0o700, Some(self.uid))?;
            self.home_store.clone()
        } else {
            let store = self.volume_store(parent_fs.mount.clone());
            ensure_directory(
                store.root.parent().expect("volume trash parent"),
                0o1777,
                None,
            )?;
            ensure_directory(&store.root, 0o700, Some(self.uid))?;
            self.register(&parent_fs.mount)?;
            store
        };
        if (self.filesystem)(&store.root)?.device != parent_fs.device {
            return Err(invalid("the store is on a different disk"));
        }
        let nanos = now
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let entry = loop {
            let entry = TrashEntry {
                id: format!("{nanos:020}-{}", Uuid::new_v4().simple()),
                metadata: EntryMetadata {
                    original: original.clone(),
                    put_at: now,
                },
                store: store.clone(),
            };
            match DirBuilder::new().mode(0o700).create(entry.directory()) {
                Ok(()) => break entry,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(at(&entry.directory(), error)),
            }
        };
        let directory = entry.directory();
        let result = (|| {
            let mut meta = tempfile::Builder::new()
                .prefix(".")
                .tempfile_in(&directory)?;
            serde_json::to_writer(&mut meta, &entry.metadata)?;
            meta.persist(directory.join(META))
                .map_err(|error| error.error)?;
            move_item(&original, &directory.join(ITEM))
        })();
        if let Err(error) = result {
            if missing_item(&directory)? {
                discard_metadata(&directory)?;
            }
            return Err(error);
        }
        Ok(entry)
    }

    pub fn list_store(&self, store: &StoreLocation) -> io::Result<StoreListing> {
        self.refresh_store(store, |_| None, None, || false)
    }

    pub fn refresh_store<'a>(
        &self,
        store: &StoreLocation,
        previous_entry: impl Fn(&str) -> Option<&'a TrashEntry>,
        recover_at: Option<SystemTime>,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<StoreListing> {
        self.check_mount(store)?;
        let mut listing = StoreListing::default();
        let mut recover_at = recover_at.filter(|_| !cancelled());
        if recover_at.is_some()
            && let Err(error) = recover_claims(store, &cancelled, &mut listing.errors)
        {
            listing.errors.push(error.to_string());
            recover_at = None;
        }
        for directory in read_directories(&store.root, store.mount.is_none())? {
            let directory = directory?;
            let result = (|| {
                if missing_item(&directory)? {
                    if let Some(now) = recover_at
                        && !cancelled()
                        && let Err(error) = discard_old_incomplete(&directory, now)
                        && error.kind() != io::ErrorKind::NotFound
                    {
                        return Err(error);
                    }
                    return Ok(None);
                }
                if let Some(entry) = directory
                    .file_name()
                    .and_then(|id| id.to_str())
                    .and_then(&previous_entry)
                {
                    return Ok(Some(entry.clone()));
                }
                read_entry(store.clone(), &directory).map(Some)
            })();
            match result {
                Ok(Some(entry)) => listing.entries.push(entry),
                Ok(None) => {}
                Err(error) => listing
                    .errors
                    .push(format!("{}: {error}", directory.display())),
            }
        }
        listing.entries.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        Ok(listing)
    }

    pub fn list(&self) -> io::Result<StoreListing> {
        let mut listing = StoreListing::default();
        for store in self.locations()? {
            match self.list_store(&store) {
                Ok(other) => {
                    listing.entries.extend(other.entries);
                    listing.errors.extend(other.errors);
                }
                Err(error) => listing
                    .errors
                    .push(format!("{}: {error}", store.root.display())),
            }
        }
        listing.entries.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        Ok(listing)
    }

    pub fn restore_id(&self, id: &str) -> io::Result<()> {
        if !valid_id(id) {
            return Err(invalid("invalid trash ID"));
        }
        let mut unavailable = Vec::new();
        for store in self.locations()? {
            if let Err(error) = self.check_mount(&store) {
                unavailable.push(format!("{}: {error}", store.root.display()));
                continue;
            }
            let directory = store.root.join(id);
            match read_entry(store, &directory) {
                Ok(entry) => return self.restore(&entry),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(at(&directory, error)),
            }
        }
        let details = if unavailable.is_empty() {
            String::new()
        } else {
            format!("; unavailable stores: {}", unavailable.join(", "))
        };
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("trash item not found{details}"),
        ))
    }

    pub fn restore(&self, entry: &TrashEntry) -> io::Result<()> {
        self.check_mount(&entry.store)?;
        let directory = entry.directory();
        let original = &entry.metadata.original;
        let parent = original
            .parent()
            .ok_or_else(|| invalid("invalid original path"))?;
        fs::metadata(parent).map_err(|error| at(parent, error))?;
        move_item(&directory.join(ITEM), original)?;
        match discard_metadata(&directory) {
            // A deletion may have claimed the entry after the item was restored.
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    pub fn free_space(&self, store: &StoreLocation) -> io::Result<u64> {
        self.check_mount(store)?;
        let path = store.mount.as_deref().unwrap_or(&self.home);
        Ok((self.filesystem)(path)?.available)
    }

    fn check_mount(&self, store: &StoreLocation) -> io::Result<()> {
        if let Some(mount) = &store.mount {
            let connected = match (self.filesystem)(mount) {
                Ok(filesystem) => filesystem.mount == *mount,
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => return Err(error),
            };
            if !connected {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "disk is not connected",
                ));
            }
        }
        if store.mount.is_some() {
            let parent = store.root.parent().expect("volume trash parent");
            if !fs::symlink_metadata(parent)?.is_dir() {
                return Err(invalid("the volume trash parent must be a directory"));
            }
        }
        match fs::symlink_metadata(&store.root) {
            Ok(metadata) if !metadata.is_dir() || metadata.uid() != self.uid => {
                return Err(invalid("store must be a directory owned by this user"));
            }
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        Ok(())
    }

    pub fn purge(&self, entry: &TrashEntry, cancelled: impl Fn() -> bool) -> io::Result<()> {
        self.check_mount(&entry.store)?;
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let source = entry.directory();
        let purging = entry.store.root.join(PURGING);
        ensure_directory(&purging, 0o700, Some(self.uid))?;
        let claimed = purging.join(&entry.id);
        rename_exclusive(&source, &claimed).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                io::Error::new(io::ErrorKind::NotFound, "trash item is gone")
            } else {
                error
            }
        })?;
        if let Err(error) = remove_claim(&purging, &claimed, &cancelled) {
            rename_exclusive(&claimed, &source).map_err(|rename| {
                io::Error::other(format!(
                    "{error}; remaining files at {}: {rename}",
                    claimed.display()
                ))
            })?;
            return Err(error);
        }
        Ok(())
    }
}

fn recover_claims(
    store: &StoreLocation,
    cancelled: &impl Fn() -> bool,
    errors: &mut Vec<String>,
) -> io::Result<()> {
    let purging = store.root.join(PURGING);
    for directory in read_directories(&purging, true)? {
        if cancelled() {
            break;
        }
        let directory = directory?;
        if let Err(error) = remove_claim(&purging, &directory, cancelled) {
            errors.push(format!("{}: {error}", directory.display()));
        }
    }
    Ok(())
}

fn discard_old_incomplete(directory: &Path, now: SystemTime) -> io::Result<()> {
    let modified = fs::symlink_metadata(directory)?.modified()?;
    if now
        .duration_since(modified)
        .is_ok_and(|age| age >= Duration::from_secs(3600))
        && missing_item(directory)?
    {
        discard_metadata(directory)?;
    }
    Ok(())
}

fn check_registration(record: &Path, contents: &str, path: &str) -> io::Result<()> {
    if contents == path {
        Ok(())
    } else {
        Err(invalid(format!(
            "unexpected mount path in {}",
            record.display()
        )))
    }
}

fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| invalid("the path is not valid UTF-8"))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn at(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn same_file(metadata: &Metadata, path: &Path) -> io::Result<bool> {
    match fs::metadata(path) {
        Ok(other) => Ok(metadata.dev() == other.dev() && metadata.ino() == other.ino()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.components()
        .zip(b.components())
        .all(|(a, b)| a.as_os_str().eq_ignore_ascii_case(b.as_os_str()))
}

fn ensure_directory(path: &Path, mode: u32, owner: Option<u32>) -> io::Result<()> {
    match DirBuilder::new().mode(mode).create(path) {
        Ok(()) => fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|error| at(path, error))?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(at(path, error)),
    }
    let metadata = fs::symlink_metadata(path).map_err(|error| at(path, error))?;
    if !metadata.is_dir() || owner.is_some_and(|uid| uid != metadata.uid()) {
        return Err(invalid(format!(
            "{} is not a suitable trash directory",
            path.display()
        )));
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    id.split_once('-').is_some_and(|(time, unique)| {
        time.len() == 20
            && time.bytes().all(|byte| byte.is_ascii_digit())
            && unique.len() == 32
            && unique.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

fn read_directories(
    root: &Path,
    allow_missing: bool,
) -> io::Result<impl Iterator<Item = io::Result<PathBuf>>> {
    let dirs = match fs::read_dir(root) {
        Ok(dirs) => Some(dirs),
        Err(error) if allow_missing && error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(at(root, error)),
    };
    Ok(dirs.into_iter().flatten().filter_map(|dir| {
        let dir = match dir {
            Ok(dir) => dir,
            Err(error) => return Some(Err(error)),
        };
        if !dir.file_name().to_str().is_some_and(valid_id) {
            return None;
        }
        match dir.file_type() {
            Ok(kind) if kind.is_dir() => Some(Ok(dir.path())),
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        }
    }))
}

fn read_entry(store: StoreLocation, directory: &Path) -> io::Result<TrashEntry> {
    if !fs::symlink_metadata(directory)?.is_dir() {
        return Err(invalid("entry must be a directory"));
    }
    let id = directory
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|id| valid_id(id))
        .ok_or_else(|| invalid("invalid trash ID"))?;
    let metadata: EntryMetadata = serde_json::from_reader(fs::File::open(directory.join(META))?)?;
    if !metadata.original.is_absolute() || metadata.original.file_name().is_none() {
        return Err(invalid("invalid original path in metadata"));
    }
    Ok(TrashEntry {
        id: id.to_owned(),
        metadata,
        store,
    })
}

fn missing_item(directory: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(directory.join(ITEM)) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn discard_metadata(directory: &Path) -> io::Result<()> {
    if let Err(error) = fs::remove_file(directory.join(META))
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    fs::remove_dir(directory)
}

fn rename_exclusive(source: &Path, destination: &Path) -> io::Result<()> {
    renameat_with(CWD, source, CWD, destination, RenameFlags::NOREPLACE).map_err(Into::into)
}

fn move_item(source: &Path, destination: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    let mode = Mode::from_raw_mode((metadata.mode() & 0o7777) as u16);
    let owner_write = Mode::WUSR;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::getuid() }
        || mode.contains(owner_write)
    {
        return rename_exclusive(source, destination);
    }
    let flags = OFlags::from_bits_retain(libc::O_EVTONLY as u32)
        | OFlags::DIRECTORY
        | OFlags::NOFOLLOW
        | OFlags::CLOEXEC;
    let opened = openat(CWD, source, flags, Mode::empty())?;
    fchmod(&opened, mode | owner_write)?;
    let moved = rename_exclusive(source, destination);
    fchmod(&opened, mode)?;
    moved
}

fn remove_claim(parent: &Path, claim: &Path, cancelled: &impl Fn() -> bool) -> io::Result<()> {
    let parent = fs::File::from(openat(CWD, parent, DIRECTORY, Mode::empty())?);
    let name = claim.file_name().expect("claim directory name");
    let opened = fs::File::from(openat(&parent, name, DIRECTORY, Mode::empty())?);
    remove_writable_directory(&parent, name, &opened, cancelled)
}

fn allocated_size(item: &Path, device: u64) -> io::Result<u64> {
    let mut pending = vec![item.to_owned()];
    let mut links = HashSet::new();
    let mut bytes = 0u64;
    while let Some(path) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.dev() != device {
            return Err(io::Error::other("entry contains a nested filesystem"));
        }
        if metadata.is_dir() {
            for child in fs::read_dir(path)? {
                pending.push(child?.path());
            }
        } else if metadata.nlink() > 1 && !links.insert(metadata.ino()) {
            continue;
        }
        bytes = bytes.saturating_add(metadata.blocks().saturating_mul(512));
    }
    Ok(bytes)
}

pub fn local_put_time(instant: SystemTime) -> io::Result<String> {
    let nanos = match instant.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    let utc = OffsetDateTime::from_unix_timestamp_nanos(nanos).map_err(io::Error::other)?;
    let seconds = utc.unix_timestamp();
    let mut local = std::mem::MaybeUninit::<libc::tm>::uninit();
    if unsafe { libc::localtime_r(&seconds, local.as_mut_ptr()) }.is_null() {
        return Err(io::Error::last_os_error());
    }
    let offset =
        i32::try_from(unsafe { local.assume_init() }.tm_gmtoff).map_err(io::Error::other)?;
    let offset = UtcOffset::from_whole_seconds(offset).map_err(io::Error::other)?;
    utc.replace_nanosecond(0)
        .map_err(io::Error::other)?
        .to_offset(offset)
        .format(&Rfc3339)
        .map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        os::unix::fs::symlink,
        sync::{
            Barrier,
            atomic::{AtomicBool, Ordering},
        },
        thread,
    };

    struct Fixture {
        _temp: tempfile::TempDir,
        base: PathBuf,
        home: PathBuf,
        volume: PathBuf,
        other: PathBuf,
        state: PathBuf,
        connected: Arc<AtomicBool>,
        stores: TrashStores,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let home = base.join("account");
            let volume = base.join("external disk");
            let other = base.join("other disk");
            let state = home.join("Library/Application Support/fief");
            for path in [&home, &volume, &other] {
                fs::create_dir(path).unwrap();
            }
            let connected = Arc::new(AtomicBool::new(true));
            let stores = TrashStores::with_filesystem(home.clone(), &state, {
                let roots = (base.clone(), volume.clone(), other.clone());
                let connected = connected.clone();
                move |path| {
                    assert!(path.starts_with(&roots.0));
                    fs::symlink_metadata(path)?;
                    let (mount, device) =
                        if path.starts_with(&roots.1) && connected.load(Ordering::Relaxed) {
                            (&roots.1, 2)
                        } else if path.starts_with(&roots.2) {
                            (&roots.2, 3)
                        } else {
                            (&roots.0, 1)
                        };
                    Ok(Filesystem {
                        mount: mount.clone(),
                        device,
                        available: 1234,
                    })
                }
            });
            Self {
                _temp: temp,
                base,
                home,
                volume,
                other,
                state,
                connected,
                stores,
            }
        }

        fn put(&self, path: &Path) -> TrashEntry {
            self.stores
                .put(path, &self.home, SystemTime::now())
                .unwrap()
        }
    }

    #[test]
    fn moves_a_symlink_and_readonly_directory_without_copying() {
        let f = Fixture::new();
        let target = f.home.join("target");
        let link = f.home.join("link");
        fs::write(&target, b"keep").unwrap();
        symlink(&target, &link).unwrap();
        let directory = f.home.join("readonly");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("child"), b"inside").unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).unwrap();
        let original_inode = fs::metadata(&directory).unwrap().ino();

        let link_entry = f.put(Path::new("link"));
        assert_eq!(
            fs::read_link(link_entry.directory().join(ITEM)).unwrap(),
            target
        );
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        let dir_entry = f.put(&directory);
        let stored = fs::metadata(dir_entry.directory().join(ITEM)).unwrap();
        assert_eq!(stored.mode() & 0o777, 0o555);
        assert_eq!(stored.ino(), original_inode);
        let report = f.stores.list().unwrap();
        assert!(report.errors.is_empty());
        assert_eq!(report.entries, [link_entry.clone(), dir_entry.clone()]);
        f.stores.restore_id(&link_entry.id).unwrap();
        f.stores.restore(&dir_entry).unwrap();
        let restored = fs::metadata(&directory).unwrap();
        assert_eq!(restored.mode() & 0o777, 0o555);
        assert_eq!(restored.ino(), original_inode);
        assert_eq!(fs::read_link(link).unwrap(), target);
        assert!(f.stores.list().unwrap().entries.is_empty());
        fs::set_permissions(directory, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn refuses_store_paths_home_and_mount_roots() {
        let f = Fixture::new();
        let source = f.home.join("entry");
        fs::write(&source, b"keep").unwrap();
        let entry = f.put(&source);
        let alias = f.base.join("alias");
        symlink(&entry.store.root, &alias).unwrap();
        for refused in [
            f.home.clone(),
            f.volume.clone(),
            f.state.clone(),
            entry.store.root.clone(),
            entry.directory(),
            entry.directory().join(ITEM),
            alias.join(&entry.id).join(ITEM),
        ] {
            assert!(
                f.stores.put(&refused, &f.home, SystemTime::now()).is_err(),
                "{}",
                refused.display()
            );
        }
        assert_eq!(f.stores.list().unwrap().entries, [entry]);
    }

    #[test]
    fn put_refuses_the_registry_and_paths_overlapping_it() {
        let f = Fixture::new();
        let registry = f.state.join("trash-volumes");
        fs::create_dir_all(registry.join("record")).unwrap();
        let mount = registry.join("record/mount");
        fs::write(&mount, f.volume.to_str().unwrap()).unwrap();
        let alias = f.base.join("registry-alias");
        symlink(&registry, &alias).unwrap();
        for path in [&registry, &mount, &alias.join("record"), &f.state] {
            let error = f.stores.put(path, &f.home, SystemTime::now()).unwrap_err();
            assert!(
                error.to_string().contains("volume registry"),
                "{path:?}: {error}"
            );
            assert_eq!(
                fs::read_to_string(&mount).unwrap(),
                f.volume.to_str().unwrap()
            );
        }
    }

    #[test]
    fn put_refuses_empty_and_dot_suffixes_before_path_normalization() {
        let f = Fixture::new();
        let folder = f.home.join("folder");
        fs::create_dir(&folder).unwrap();
        for (path, reason) in [
            ("", "empty path"),
            (".", "refusing to put '.' or '..'"),
            ("..", "refusing to put '.' or '..'"),
            ("folder/.", "refusing to put '.' or '..'"),
            ("folder/.///", "refusing to put '.' or '..'"),
            ("folder/../", "refusing to put '.' or '..'"),
        ] {
            let error = f
                .stores
                .put(Path::new(path), &f.home, SystemTime::now())
                .unwrap_err();
            assert!(error.to_string().contains(reason), "{path:?}: {error}");
            assert!(folder.is_dir());
        }
    }

    #[test]
    fn restore_never_replaces_existing_destinations_or_creates_parents() {
        let f = Fixture::new();
        let parent = f.home.join("original");
        fs::create_dir(&parent).unwrap();
        let path = parent.join("child");
        fs::write(&path, b"saved").unwrap();
        let entry = f.put(&path);
        symlink(f.home.join("missing"), &path).unwrap();
        assert_eq!(
            f.stores.restore(&entry).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
        assert_eq!(fs::read(entry.directory().join(ITEM)).unwrap(), b"saved");
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&parent).unwrap();
        assert_eq!(
            f.stores.restore(&entry).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(entry.directory().join(ITEM).exists());
        fs::create_dir(parent).unwrap();
        f.stores.restore(&entry).unwrap();
        assert_eq!(fs::read(path).unwrap(), b"saved");
    }

    #[test]
    fn failed_rename_leaves_the_source_and_removes_the_incomplete_entry() {
        let f = Fixture::new();
        let parent = f.home.join("readonly-parent");
        let path = parent.join("file");
        fs::create_dir(&parent).unwrap();
        fs::write(&path, b"retained").unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
        let result = f.stores.put(&path, &f.home, SystemTime::now());
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(path).unwrap(), b"retained");
        assert_eq!(fs::read_dir(f.state.join("trash")).unwrap().count(), 0);
    }

    #[test]
    fn concurrent_puts_keep_every_entry_and_volume_registration() {
        let f = Fixture::new();
        let barrier = Barrier::new(12);
        let now = SystemTime::now();
        thread::scope(|scope| {
            for index in 0..12 {
                let store = &f.stores;
                let barrier = &barrier;
                let root = if index % 2 == 0 { &f.volume } else { &f.other };
                scope.spawn(move || {
                    let path = root.join(index.to_string());
                    fs::write(&path, index.to_string()).unwrap();
                    barrier.wait();
                    store.put(&path, root, now).unwrap();
                });
            }
        });
        let locations = f.stores.locations().unwrap();
        assert_eq!(locations.len(), 3);
        assert_eq!(locations[1].mount.as_ref(), Some(&f.volume));
        for disk in [&f.volume, &f.other] {
            let shared = disk.join(VOLUME_FOLDER);
            assert_eq!(fs::metadata(&shared).unwrap().mode() & 0o7777, 0o1777);
            assert_eq!(
                fs::metadata(shared.join(f.stores.uid.to_string()))
                    .unwrap()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        let list = f.stores.list().unwrap();
        assert!(list.errors.is_empty());
        assert_eq!(list.entries.len(), 12);
        assert!(list.entries.windows(2).all(|pair| pair[0].id < pair[1].id));
        f.connected.store(false, Ordering::Relaxed);
        let list = f.stores.list().unwrap();
        assert_eq!(list.entries.len(), 6);
        assert_eq!(list.errors.len(), 1);
        assert!(list.errors[0].ends_with("disk is not connected"));
        fs::rename(&f.volume, f.base.join("ejected disk")).unwrap();
        let list = f.stores.list().unwrap();
        assert_eq!(list.entries.len(), 6);
        assert_eq!(list.errors.len(), 1);
        assert!(
            list.errors[0].ends_with("disk is not connected"),
            "{}",
            list.errors[0]
        );
    }

    #[test]
    fn a_claim_and_a_restore_cannot_both_take_the_item() {
        let f = Fixture::new();
        let path = f.home.join("raced");
        fs::write(&path, b"contents").unwrap();
        let entry = f.put(&path);
        let claimed = Barrier::new(2);
        let release = Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                let calls = Cell::new(0);
                f.stores
                    .purge(&entry, || {
                        calls.set(calls.get() + 1);
                        if calls.get() == 2 {
                            claimed.wait();
                            release.wait();
                        }
                        false
                    })
                    .unwrap();
            });
            claimed.wait();
            let restore = f.stores.restore(&entry);
            release.wait();
            assert_eq!(restore.unwrap_err().kind(), io::ErrorKind::NotFound);
        });
        assert!(!path.exists());
        assert!(f.stores.list().unwrap().entries.is_empty());
        fs::write(&path, b"contents").unwrap();
        let entry = f.put(&path);
        f.stores.restore(&entry).unwrap();
        assert_eq!(
            f.stores.purge(&entry, || false).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(fs::read(path).unwrap(), b"contents");
    }

    #[test]
    fn purges_readonly_trees_and_recovers_older_incomplete_entries() {
        let f = Fixture::new();
        let path = f.home.join("readonly");
        fs::create_dir_all(path.join("nested")).unwrap();
        fs::write(path.join("nested/child"), b"remove").unwrap();
        for folder in [path.join("nested"), path.clone()] {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o555)).unwrap();
        }
        let entry = f.put(&path);
        f.stores.purge(&entry, || false).unwrap();
        assert!(!entry.directory().exists());
        let now = SystemTime::now();
        let record = |n| {
            entry
                .store
                .root
                .join(format!("{n:020}-{}", Uuid::new_v4().simple()))
        };
        let old = record(1);
        let young = record(2);
        fs::create_dir(&old).unwrap();
        fs::create_dir(&young).unwrap();
        fs::File::open(&old)
            .unwrap()
            .set_modified(now - Duration::from_secs(3601))
            .unwrap();
        fs::write(&path, b"first delete attempt").unwrap();
        let pending = f.put(&path);
        let abandoned = pending.store.root.join(PURGING).join(&pending.id);
        fs::rename(pending.directory(), &abandoned).unwrap();
        assert!(
            f.stores
                .refresh_store(&entry.store, |_| None, Some(now), || false)
                .unwrap()
                .errors
                .is_empty()
        );
        assert!(!abandoned.exists());
        assert!(!old.exists());
        assert!(young.is_dir());
    }

    #[test]
    fn a_known_entry_whose_item_is_gone_is_no_longer_listed() {
        let f = Fixture::new();
        let path = f.home.join("restored");
        fs::write(&path, b"x").unwrap();
        let entry = f.put(&path);
        let known = |id: &str| (id == entry.id()).then_some(&entry);
        let listed = f
            .stores
            .refresh_store(&entry.store, known, None, || false)
            .unwrap();
        assert_eq!(listed.entries, std::slice::from_ref(&entry));
        fs::rename(entry.directory().join(ITEM), &path).unwrap();
        let listed = f
            .stores
            .refresh_store(&entry.store, known, None, || false)
            .unwrap();
        assert!(listed.entries.is_empty());
    }

    #[test]
    fn allocated_size_counts_hard_links_once_and_leaves_symlink_targets_out() {
        let f = Fixture::new();
        let contents = f.home.join("tree");
        let unrelated = f.home.join("outside");
        fs::create_dir(&contents).unwrap();
        fs::write(&unrelated, [9; 16384]).unwrap();
        let file = contents.join("first");
        fs::write(&file, [2; 16384]).unwrap();
        fs::hard_link(&file, contents.join("second")).unwrap();
        let link = contents.join("symlink");
        symlink(unrelated, &link).unwrap();
        let expected: u64 = [&contents, &file, &link]
            .iter()
            .map(|path| fs::symlink_metadata(path).unwrap().blocks() * 512)
            .sum();
        let entry = f.put(&contents);
        assert_eq!(entry.allocated_size().unwrap(), expected);
    }
}
