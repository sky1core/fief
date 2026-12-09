use crate::conversation::ParsedFile;
use fief_core::protocol::{GitHead, GitInfo};
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

const MAX_METADATA_BYTES: usize = 4096;

#[derive(Default)]
pub struct GitHeads {
    heads: HashMap<(u64, u64), Option<GitHead>>,
    head_files: HashMap<(u64, u64), ParsedFile<Option<GitHead>>>,
    workdirs: HashMap<PathBuf, Option<GitInfo>>,
}

impl GitHeads {
    pub fn begin_round(&mut self) {
        self.head_files.retain(|id, _| self.heads.contains_key(id));
        self.heads.clear();
        self.workdirs.clear();
    }

    pub fn read_git_info(&mut self, cwd: &Path) -> Option<GitInfo> {
        if let Some(info) = self.workdirs.get(cwd) {
            return info.clone();
        }
        let info = self.read_workdir(cwd);
        self.workdirs.insert(cwd.to_owned(), info.clone());
        info
    }

    fn read_workdir(&mut self, cwd: &Path) -> Option<GitInfo> {
        let GitLayout {
            root,
            git_dir,
            common_dir,
            git_dir_id,
        } = read_git_layout(cwd)?;
        let git_dir_id = match git_dir_id {
            Some(id) => id,
            None => {
                let metadata = fs::metadata(&git_dir).ok()?;
                (metadata.dev(), metadata.ino())
            }
        };
        let head = self
            .heads
            .entry(git_dir_id)
            .or_insert_with(|| {
                self.head_files
                    .entry(git_dir_id)
                    .or_default()
                    .read(&git_dir.join("HEAD"), |file, version| {
                        Some(parse_head(&read_metadata_bytes(file, version.length)?))
                    })
                    .and_then(|(_, head)| head.clone())
            })
            .clone()?;
        let name = |path: &Path| Some(path.file_name()?.to_str()?.to_owned());
        let (repo, worktree) = match common_dir.as_deref() {
            Some(common) => {
                let repo = if common.file_name()? == ".git" {
                    common.parent()?
                } else {
                    common
                };
                (name(repo)?, Some(name(&root)?))
            }
            None => (name(&root)?, None),
        };
        let repository = match common_dir {
            Some(common) => common,
            None => git_dir.canonicalize().ok()?,
        };
        Some(GitInfo {
            root,
            repository,
            repo,
            worktree,
            head,
        })
    }
}

pub fn worktree_for_file(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    if parent
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        return Some(read_git_layout(&parent.canonicalize().ok()?)?.root);
    }
    Some(read_git_layout(parent)?.root)
}

pub(crate) struct GitLayout {
    pub(crate) root: PathBuf,
    pub(crate) git_dir: PathBuf,
    pub(crate) common_dir: Option<PathBuf>,
    git_dir_id: Option<(u64, u64)>,
}

pub(crate) fn read_git_layout(cwd: &Path) -> Option<GitLayout> {
    for root in cwd.ancestors() {
        let entry = root.join(".git");
        let metadata = match fs::symlink_metadata(&entry) {
            Ok(metadata) if metadata.is_symlink() => fs::metadata(&entry).ok()?,
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let git_dir = if metadata.is_dir() {
            entry
        } else if metadata.is_file() {
            parse_git_dir(&read_metadata(&entry)?, root)?
        } else {
            return None;
        };
        let common_dir = if metadata.is_file() {
            let path = git_dir.join("commondir");
            match fs::symlink_metadata(&path) {
                Ok(_) => {
                    let bytes = read_metadata(&path)?;
                    let dir = single_line(&bytes)?;
                    if dir.is_empty() {
                        return None;
                    }
                    let common = git_dir.join(OsStr::from_bytes(dir)).canonicalize().ok()?;
                    if !common.is_dir() {
                        return None;
                    }
                    Some(common)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(_) => return None,
            }
        } else {
            None
        };
        return Some(GitLayout {
            root: root.to_owned(),
            git_dir,
            common_dir,
            git_dir_id: metadata.is_dir().then(|| (metadata.dev(), metadata.ino())),
        });
    }
    None
}

pub(crate) fn read_metadata(path: &Path) -> Option<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    read_metadata_bytes(&file, metadata.len())
}

pub(crate) fn read_metadata_bytes(file: &File, length: u64) -> Option<Vec<u8>> {
    if length > MAX_METADATA_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take((MAX_METADATA_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= MAX_METADATA_BYTES).then_some(bytes)
}

fn single_line(bytes: &[u8]) -> Option<&[u8]> {
    let line = bytes
        .strip_suffix(b"\r\n")
        .or_else(|| bytes.strip_suffix(b"\n"))
        .unwrap_or(bytes);
    (!line.iter().any(|byte| matches!(byte, b'\r' | b'\n' | 0))).then_some(line)
}

fn parse_git_dir(bytes: &[u8], dir: &Path) -> Option<PathBuf> {
    let path = single_line(bytes)?.strip_prefix(b"gitdir: ")?;
    (!path.is_empty()).then(|| dir.join(OsStr::from_bytes(path)))
}

fn parse_head(bytes: &[u8]) -> Option<GitHead> {
    let head = single_line(bytes)?;
    let head = str::from_utf8(head).ok()?;
    if let Some(branch) = head.strip_prefix("ref: refs/heads/") {
        let valid = !branch.ends_with('.')
            && !branch.contains("..")
            && !branch.contains("@{")
            && !branch
                .bytes()
                .any(|byte| byte.is_ascii_control() || b" ~^:?*[\\".contains(&byte))
            && branch
                .split('/')
                .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"));
        return valid.then(|| GitHead::Branch(branch.to_owned()));
    }
    (matches!(head.len(), 40 | 64) && head.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| GitHead::Detached(head[..7].to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_and_worktree_names_come_from_the_git_layout() {
        let temp = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("fief-git-{}", uuid::Uuid::new_v4()));
        let branch = "ref: refs/heads/main\n";
        for (name, contents) in [
            ("main/.git/HEAD", branch),
            ("main/.git/worktrees/build/HEAD", branch),
            ("main/.git/worktrees/build/commondir", "../..\n"),
            ("linked/.git", "gitdir: ../main/.git/worktrees/build\n"),
            ("project.git/worktrees/build/HEAD", branch),
            ("project.git/worktrees/build/commondir", "../..\n"),
            (
                "linked-bare/.git",
                "gitdir: ../project.git/worktrees/build\n",
            ),
            ("main/.git/modules/sub/HEAD", branch),
            ("main/sub/.git", "gitdir: ../.git/modules/sub\n"),
        ] {
            let path = temp.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        fs::create_dir_all(temp.join("main/deep/folder")).unwrap();
        let results = [
            "main",
            "linked",
            "linked-bare",
            "main/sub",
            "main/deep/folder",
        ]
        .map(|cwd| GitHeads::default().read_git_info(&temp.join(cwd)));
        let canonical = temp.canonicalize().unwrap();
        fs::remove_dir_all(&temp).unwrap();
        let expected = [
            ("main", None, "main", "main/.git"),
            ("main", Some("linked"), "linked", "main/.git"),
            (
                "project.git",
                Some("linked-bare"),
                "linked-bare",
                "project.git",
            ),
            ("sub", None, "main/sub", "main/.git/modules/sub"),
            ("main", None, "main", "main/.git"),
        ]
        .map(|(repo, worktree, root, repository)| {
            Some(GitInfo {
                root: temp.join(root),
                repository: canonical.join(repository),
                repo: repo.into(),
                worktree: worktree.map(str::to_owned),
                head: GitHead::Branch("main".into()),
            })
        });
        assert_eq!(results, expected);
    }

    #[test]
    fn head_identifies_branches_and_abbreviates_detached_commits() {
        assert_eq!(
            parse_head("ref: refs/heads/feature/한글\r\n".as_bytes()),
            Some(GitHead::Branch("feature/한글".into()))
        );
        for hash in [
            "abcdef0123456789abcdef0123456789abcdef01",
            "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789",
        ] {
            assert_eq!(
                parse_head(hash.as_bytes()),
                Some(GitHead::Detached(hash[..7].into()))
            );
        }
    }

    #[test]
    fn head_rejects_malformed_or_non_branch_refs_and_invalid_hashes() {
        for head in [
            "",
            "ref: refs/tags/v1\n",
            "ref: refs/heads/\n",
            "ref: refs/heads/.invalid\n",
            "ref: refs/heads/feature/.hidden",
            "ref: refs/heads/feature//x",
            "ref: refs/heads/feature/x.lock",
            "ref: refs/heads/main ",
            "ref: refs/heads/main\nignored",
            "ref: refs/heads/feature@{y}",
            "abcdef0",
            "zbcdef0123456789abcdef0123456789abcdef01",
        ] {
            assert_eq!(parse_head(head.as_bytes()), None, "{head:?}");
        }
        assert_eq!(parse_head(b"ref: refs/heads/\xff"), None);
    }

    #[test]
    fn git_file_paths_resolve_from_the_containing_directory() {
        let cwd = Path::new("/work/tree");
        assert_eq!(
            parse_git_dir(b"gitdir: ../metadata/work tree\n", cwd),
            Some(cwd.join("../metadata/work tree"))
        );
        assert_eq!(
            parse_git_dir(b"gitdir: /metadata/worktree\r\n", cwd),
            Some(PathBuf::from("/metadata/worktree"))
        );
        assert_eq!(parse_git_dir(b"gitdir: \n", cwd), None);
        assert_eq!(parse_git_dir(b"gitdir: ../metadata\nignored", cwd), None);
        assert_eq!(parse_git_dir(b"../metadata/worktree", cwd), None);
    }
}
