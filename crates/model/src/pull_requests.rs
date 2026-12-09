use fief_core::protocol::{GitHead, GitInfo};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const REFRESH_AGE: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct PullRequestKey {
    repository: PathBuf,
    worktree: PathBuf,
    branch: String,
}

impl PullRequestKey {
    pub fn for_git(git: &GitInfo) -> Option<Self> {
        let GitHead::Branch(branch) = &git.head else {
            return None;
        };
        Some(Self {
            repository: git.repository.clone(),
            worktree: git.root.clone(),
            branch: branch.clone(),
        })
    }

    pub fn worktree(&self) -> &Path {
        &self.worktree
    }

    pub fn branch(&self) -> &str {
        &self.branch
    }
}

enum Lookup {
    InFlight(Option<u64>),
    Checked { number: Option<u64>, at: Instant },
    Expired(Option<u64>),
}

impl Lookup {
    fn number(&self) -> Option<u64> {
        match self {
            Self::InFlight(number) | Self::Checked { number, .. } | Self::Expired(number) => {
                *number
            }
        }
    }
}

#[derive(Default)]
pub struct PullRequestCache(HashMap<PullRequestKey, Lookup>);

impl PullRequestCache {
    pub fn needs_lookup(&self, key: &PullRequestKey) -> bool {
        matches!(self.0.get(key), None | Some(Lookup::Expired(_)))
    }

    pub fn number(&self, key: &PullRequestKey) -> Option<u64> {
        self.0.get(key).and_then(Lookup::number)
    }

    pub fn expire(&mut self, now: Instant) {
        for lookup in self.0.values_mut() {
            if let Lookup::Checked { number, at } = *lookup
                && now.duration_since(at) > REFRESH_AGE
            {
                *lookup = Lookup::Expired(number);
            }
        }
    }

    pub fn begin_lookups(
        &mut self,
        pairs: impl IntoIterator<Item = PullRequestKey>,
    ) -> Vec<PullRequestKey> {
        let mut lookups = Vec::new();
        for key in pairs {
            if !self.needs_lookup(&key) {
                continue;
            }
            let previous = self.number(&key);
            self.0.insert(key.clone(), Lookup::InFlight(previous));
            lookups.push(key);
        }
        lookups
    }

    pub fn finish(&mut self, key: PullRequestKey, number: Option<u64>, at: Instant) -> bool {
        let previous = self.0.insert(key, Lookup::Checked { number, at });
        previous.and_then(|entry| entry.number()) != number
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(worktree: &str, branch: &str) -> PullRequestKey {
        PullRequestKey::for_git(&GitInfo {
            repository: "/repo/.git".into(),
            root: worktree.into(),
            repo: "repo".into(),
            worktree: None,
            head: GitHead::Branch(branch.into()),
        })
        .unwrap()
    }

    #[test]
    fn looks_up_new_pairs_once_and_expired_pairs_once_when_shown() {
        let mut cache = PullRequestCache::default();
        let first = key("/repo", "main");
        let other = key("/linked", "main");
        let hidden = key("/repo", "hidden");
        let start = Instant::now();
        let boundary = start + REFRESH_AGE;
        let stale = boundary + Duration::from_millis(1);
        assert_eq!(
            cache.begin_lookups([first.clone(), first.clone(), other.clone(), hidden.clone()]),
            [first.clone(), other.clone(), hidden.clone()]
        );
        cache.expire(stale);
        assert!(cache.begin_lookups([first.clone()]).is_empty());
        assert!(cache.finish(first.clone(), Some(4321), start));
        assert!(!cache.finish(other.clone(), None, start));
        assert!(cache.finish(hidden.clone(), Some(7), start));
        cache.expire(boundary);
        assert!(
            cache
                .begin_lookups([first.clone(), other.clone(), hidden.clone()])
                .is_empty()
        );

        cache.expire(stale);
        assert!(cache.needs_lookup(&hidden));
        assert_eq!(
            cache.begin_lookups([first.clone(), first.clone(), other.clone()]),
            [first.clone(), other.clone()]
        );
        assert_eq!(cache.number(&first), Some(4321));
        assert!(cache.finish(first.clone(), None, stale));
        assert_eq!(cache.number(&first), None);
        assert!(cache.begin_lookups([first]).is_empty());

        assert_eq!(cache.number(&hidden), Some(7));
        assert_eq!(
            cache.begin_lookups([hidden.clone()]),
            std::slice::from_ref(&hidden)
        );
        assert!(cache.begin_lookups([hidden]).is_empty());
    }
}
