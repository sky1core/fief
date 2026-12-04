use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs, io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub enum Loaded<T> {
    Saved(T),
    Missing,
    Invalid { reason: String, moved_to: PathBuf },
}

pub(crate) fn load<T: DeserializeOwned>(
    path: &Path,
    validate: impl FnOnce(&T) -> Result<(), String>,
) -> io::Result<Loaded<T>> {
    load_with(path, |bytes| {
        let value = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        validate(&value)?;
        Ok(value)
    })
}

pub(crate) fn load_with<T>(
    path: &Path,
    decode: impl FnOnce(&[u8]) -> Result<T, String>,
) -> io::Result<Loaded<T>> {
    let reason = match fs::read(path) {
        Ok(bytes) => match decode(&bytes) {
            Ok(value) => return Ok(Loaded::Saved(value)),
            Err(reason) => reason,
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Loaded::Missing),
        Err(error) => error.to_string(),
    };
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let moved_to = path.with_extension(format!("invalid-{stamp}.json"));
    fs::rename(path, &moved_to).map_err(|error| {
        io::Error::other(format!(
            "{reason}. The file could not be moved aside: {error}"
        ))
    })?;
    Ok(Loaded::Invalid { reason, moved_to })
}

pub fn save<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, bytes)?;
    fs::rename(&temporary, path)
}
