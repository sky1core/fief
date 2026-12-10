use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

const PROTECTED_HOME_CHILDREN: [&str; 7] = [
    "Desktop",
    "Documents",
    "Downloads",
    "Library",
    "Movies",
    "Music",
    "Pictures",
];
const NEVER_ENTER_HOME: [&str; 5] = [
    "Music/Music",
    "Music/iTunes",
    "Movies/TV",
    "Library/Containers",
    "Library/Group Containers",
];

pub(super) struct RustSearch<'a> {
    home: &'a Path,
    mounts: Vec<PathBuf>,
}

impl<'a> RustSearch<'a> {
    pub(super) fn new(home: &'a Path, mounts: Vec<PathBuf>) -> Self {
        Self { home, mounts }
    }

    pub(super) fn roots(
        &'a self,
        recent: &'a [PathBuf],
        added: &'a [PathBuf],
    ) -> impl Iterator<Item = &'a Path> {
        let home_mount = self.mount_at(self.home);
        std::iter::once(self.home)
            .chain(recent.iter().map(PathBuf::as_path).filter(move |path| {
                self.mount_at(path) == home_mount
                    && !path
                        .ancestors()
                        .any(|part| self.protected_home_child(part) || volume_gateway(part))
            }))
            .chain(added.iter().map(PathBuf::as_path))
            .filter(|path| !path.ancestors().any(|part| self.never_enter(part)))
    }

    pub(super) fn may_descend(&self, path: &Path) -> bool {
        !self.protected_home_child(path)
            && !self.never_enter(path)
            && !volume_gateway(path)
            && !self
                .mounts
                .iter()
                .any(|mount| same_startup_path(mount, path))
    }

    fn mount_at(&self, path: &Path) -> Option<&Path> {
        path.ancestors().find_map(|part| {
            self.mounts
                .iter()
                .find(|mount| same_startup_path(mount, part))
                .map(PathBuf::as_path)
        })
    }

    fn protected_home_child(&self, path: &Path) -> bool {
        path.parent()
            .is_some_and(|parent| same_startup_path(parent, self.home))
            && path.file_name().is_some_and(|name| {
                PROTECTED_HOME_CHILDREN
                    .iter()
                    .any(|folder| name.eq_ignore_ascii_case(OsStr::new(folder)))
            })
    }

    fn never_enter(&self, path: &Path) -> bool {
        const PHOTOS_SUFFIX: &[u8] = b".photoslibrary";
        path.file_name()
            .and_then(|name| {
                name.as_encoded_bytes()
                    .last_chunk::<{ PHOTOS_SUFFIX.len() }>()
            })
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(PHOTOS_SUFFIX))
            || path.parent().is_some_and(|parent| {
                parent
                    .parent()
                    .is_some_and(|grandparent| same_startup_path(grandparent, self.home))
                    && NEVER_ENTER_HOME.iter().any(|folder| {
                        let folder = Path::new(folder);
                        names_equal(
                            parent.file_name(),
                            folder.parent().and_then(Path::file_name),
                        ) && names_equal(path.file_name(), folder.file_name())
                    })
            })
    }
}

fn names_equal(left: Option<&OsStr>, right: Option<&OsStr>) -> bool {
    left.zip(right)
        .is_some_and(|(left, right)| left.eq_ignore_ascii_case(right))
}

fn same_path(left: &Path, right: &Path) -> bool {
    let mut right = right.components().rev();
    left.components().rev().all(|part| {
        right
            .next()
            .is_some_and(|other| part.as_os_str().eq_ignore_ascii_case(other.as_os_str()))
    }) && right.next().is_none()
}

fn same_startup_path(left: &Path, right: &Path) -> bool {
    fn relative(path: &Path) -> &Path {
        let mut parts = path.components();
        parts.next();
        let relative = parts.as_path();
        for name in ["System", "Volumes", "Data"] {
            if !parts
                .next()
                .is_some_and(|part| part.as_os_str().eq_ignore_ascii_case(OsStr::new(name)))
            {
                return relative;
            }
        }
        if parts.as_path().as_os_str().is_empty() {
            return relative;
        }
        parts.as_path()
    }

    same_path(left, right) || same_path(relative(left), relative(right))
}

fn volume_gateway(path: &Path) -> bool {
    same_path(path, Path::new("/Volumes")) || same_path(path, Path::new("/System/Volumes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_paths_on_other_volumes_are_excluded_before_walking_roots() {
        let home = Path::new("/Users/fief");
        let data = &Path::new("/System/Volumes").join("Data");
        let search = RustSearch::new(home, vec!["/".into(), data.join("mnt/share")]);
        let recent = [
            Path::new("/volumes").join("Removable/project"),
            Path::new("/Volumes").join("Network/project"),
            data.join("Users/fief/Documents/project"),
            "/mnt/share/project".into(),
            "/Volumes-other/project".into(),
        ];

        assert_eq!(
            search.roots(&recent, &[]).collect::<Vec<_>>(),
            [home, Path::new("/Volumes-other/project")]
        );
        assert_eq!(
            search.roots(&recent, &recent[..1]).collect::<Vec<_>>(),
            [
                home,
                Path::new("/Volumes-other/project"),
                recent[0].as_path()
            ]
        );
        assert!(!search.may_descend(Path::new("/mnt/share")));
    }

    #[test]
    fn protected_home_folders_are_neither_entered_nor_searched_from_recent_folders() {
        let home = Path::new("/Users/fief");
        let search = RustSearch::new(home, vec!["/".into()]);
        for name in [
            "Desktop",
            "Documents",
            "Downloads",
            "Library",
            "Movies",
            "Music",
            "Pictures",
            "documents",
        ] {
            let folder = home.join(name);
            assert!(!search.may_descend(&folder), "{name}");
            let recent = [folder.join("project")];
            assert_eq!(
                search.roots(&recent, &[]).collect::<Vec<_>>(),
                [home],
                "{name}"
            );
        }
        let project = home.join("projects/app");
        assert!(search.may_descend(&project));
        assert_eq!(
            search
                .roots(std::slice::from_ref(&project), &[])
                .collect::<Vec<_>>(),
            [home, project.as_path()]
        );
    }

    #[test]
    fn the_startup_disk_alias_cannot_override_media_exclusions() {
        let home = Path::new("/Users/fief");
        let data = &Path::new("/System/Volumes").join("Data");
        let search = RustSearch::new(home, vec!["/".into(), data.into()]);
        let added = [
            data.join("Users/fief/Library/Containers/project"),
            data.join("Users/fief/Library/Developer/project"),
        ];
        assert_eq!(
            search.roots(&[], &added).collect::<Vec<_>>(),
            [home, added[1].as_path()]
        );
        assert!(!search.may_descend(&data.join("Users/fief/Library/Group Containers")));
    }
}
