mod docker;
mod files;
mod tools;

pub use docker::{DockerCache, DockerEngine};
pub use files::{
    CacheRemovalError, DirectoryCache, DirectoryCleanup, DirectoryKind, DirectoryUsage,
    GoBuildCache, RunningCachePrograms, rust_caches, xcode_caches,
};
pub(crate) use tools::run;
pub use tools::{CacheTools, GoCaches};

use crate::timestamp::parse_rfc3339;
use std::{
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

fn timestamp(value: &str) -> Option<SystemTime> {
    parse_rfc3339(value).map(SystemTime::from)
}

fn directory(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || !fs::symlink_metadata(path).ok()?.is_dir() {
        return None;
    }
    let path = path.canonicalize().ok()?;
    path.parent()?;
    Some(path)
}
