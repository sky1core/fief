use super::stored::{self, Loaded};
use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
};

const LIMIT: usize = 10;

#[derive(Clone)]
pub struct RecentFolders {
    path: Option<PathBuf>,
    folders: Vec<PathBuf>,
}

impl RecentFolders {
    pub(crate) fn load(path: PathBuf) -> (Self, Option<String>) {
        let loaded = stored::load::<Vec<PathBuf>>(&path, |folders| {
            if folders.len() > LIMIT {
                return Err(format!("more than {LIMIT} recent folders"));
            }
            let mut seen = HashSet::new();
            for folder in folders {
                if !folder.is_absolute() {
                    return Err(format!("folder path is not absolute: {}", folder.display()));
                }
                if !seen.insert(folder) {
                    return Err(format!("duplicate folder path: {}", folder.display()));
                }
            }
            Ok(())
        });
        let (folders, notice, saving) = match loaded {
            Ok(Loaded::Saved(folders)) => (folders, None, true),
            Ok(Loaded::Missing) => (Vec::new(), None, true),
            Ok(Loaded::Invalid { reason, moved_to }) => (
                Vec::new(),
                Some(format!(
                    "Recent folders could not be read ({reason}). The file was moved to {}.",
                    moved_to.display()
                )),
                true,
            ),
            Err(error) => (
                Vec::new(),
                Some(format!(
                    "Recent folders at {} could not be read: {error}. Changes will not be saved during this run.",
                    path.display()
                )),
                false,
            ),
        };
        (
            Self {
                path: saving.then_some(path),
                folders,
            },
            notice,
        )
    }

    pub fn folders(&self) -> &[PathBuf] {
        &self.folders
    }

    pub fn record(&mut self, cwd: &Path) -> bool {
        if self.folders.first().is_some_and(|folder| folder == cwd) {
            return false;
        }
        self.folders.retain(|folder| folder != cwd);
        self.folders.insert(0, cwd.to_owned());
        self.folders.truncate(LIMIT);
        true
    }

    pub fn clear(&mut self) -> bool {
        if self.folders.is_empty() {
            return false;
        }
        self.folders.clear();
        true
    }

    pub fn save(&self) -> io::Result<()> {
        if let Some(path) = &self.path {
            stored::save(path, &self.folders)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn records_folders_in_recency_order_without_duplicates() {
        let mut recent = RecentFolders {
            path: None,
            folders: Vec::new(),
        };
        for index in 0..12 {
            assert!(recent.record(Path::new(&format!("/project-{index}"))));
        }
        assert_eq!(
            recent.folders(),
            (2..12)
                .rev()
                .map(|index| PathBuf::from(format!("/project-{index}")))
                .collect::<Vec<_>>()
        );
        let folder = Path::new("/project-5");
        assert!(recent.record(folder));
        assert!(!recent.record(folder));
        assert_eq!(recent.folders()[0], folder);
        assert_eq!(recent.folders().len(), LIMIT);
        assert!(!recent.folders()[1..].iter().any(|entry| entry == folder));
    }

    #[test]
    fn recent_folders_survive_save_and_load() {
        let dir = std::env::temp_dir().join(format!("fief-recent-{}", uuid::Uuid::new_v4()));
        let path = dir.join("recent_folders.json");
        let (mut recent, notice) = RecentFolders::load(path.clone());
        assert!(notice.is_none());
        assert!(recent.folders().is_empty());
        recent.record(Path::new("/first"));
        recent.record(Path::new("/second"));
        recent.save().unwrap();

        let (mut loaded, notice) = RecentFolders::load(path.clone());
        assert!(notice.is_none());
        assert_eq!(
            loaded.folders(),
            [PathBuf::from("/second"), PathBuf::from("/first")]
        );
        assert!(loaded.clear());
        assert!(!loaded.clear());
        loaded.save().unwrap();
        assert!(RecentFolders::load(path).0.folders().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn relative_paths_invalidate_the_recent_folders_file() {
        assert_invalid_file(r#"["/first", "relative"]"#, "not absolute");
    }

    #[test]
    fn more_than_ten_paths_invalidate_the_recent_folders_file() {
        let folders: Vec<_> = (0..11).map(|index| format!("/project-{index}")).collect();
        assert_invalid_file(&serde_json::to_string(&folders).unwrap(), "more than 10");
    }

    #[test]
    fn duplicate_paths_invalidate_the_recent_folders_file() {
        assert_invalid_file(r#"["/first", "/second", "/first"]"#, "duplicate");
    }

    #[test]
    fn an_unreadable_file_is_preserved_before_saving_new_recent_folders() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("fief-recent-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("recent_folders.json");
        let original = r#"["/original"]"#;
        fs::write(&path, original).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(
            fs::read(&path).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        let (mut recent, notice) = RecentFolders::load(path.clone());
        recent.record(Path::new("/new"));
        recent.save().unwrap();
        let backup = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|file| file != &path);
        let preserved = backup.as_ref().map(|file| {
            fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
            fs::read_to_string(file).unwrap()
        });
        let saved = fs::read_to_string(&path).unwrap();
        fs::remove_dir_all(dir).unwrap();

        assert_eq!(preserved.as_deref(), Some(original), "{notice:?}");
        assert!(
            notice
                .unwrap()
                .contains(&backup.unwrap().display().to_string())
        );
        assert!(saved.contains("/new"));
    }

    #[test]
    fn a_failed_move_disables_writes_for_the_rest_of_the_run() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("fief-recent-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("recent_folders.json");
        let original = r#"["/original"]"#;
        fs::write(&path, original).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let (mut recent, notice) = RecentFolders::load(path.clone());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        recent.record(Path::new("/new"));
        recent.save().unwrap();
        let preserved = fs::read_to_string(&path).unwrap();
        fs::remove_dir_all(dir).unwrap();

        assert_eq!(preserved, original);
        assert!(
            notice
                .unwrap()
                .contains("will not be saved during this run")
        );
    }

    fn assert_invalid_file(json: &str, expected_reason: &str) {
        let dir = std::env::temp_dir().join(format!("fief-recent-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("recent_folders.json");
        fs::write(&path, json).unwrap();

        let (recent, notice) = RecentFolders::load(path.clone());
        let files: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1);
        let preserved = fs::read_to_string(&files[0]).unwrap();
        fs::remove_dir_all(dir).unwrap();

        assert!(recent.folders().is_empty());
        assert_ne!(files[0], path);
        assert_eq!(preserved, json);
        let notice = notice.expect("invalid recent folders notice");
        assert!(notice.contains(expected_reason), "{notice}");
        assert!(notice.contains(&files[0].display().to_string()), "{notice}");
    }
}
