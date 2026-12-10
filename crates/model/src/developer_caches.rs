#[cfg(target_os = "macos")]
mod rust_search;

use crate::cleanup_period::{CleanupPeriod, PeriodUnit};
use fief_external::developer_caches::{
    CacheTools, DirectoryCache, DirectoryCleanup, DirectoryKind, DirectoryUsage, DockerCache,
    DockerEngine, GoBuildCache, RunningCachePrograms, rust_caches, xcode_caches,
};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    io,
    num::NonZeroU32,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const GO_MTIME_GRANULARITY: Duration = Duration::from_secs(60 * 60);
const RUST_SEARCH_DEPTH: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "StoredCacheSettings")]
pub struct CacheSettings {
    pub period: CleanupPeriod,
    pub automatic: bool,
    pub search_folders: Vec<PathBuf>,
    pub last_run: Option<SystemTime>,
}

#[derive(Deserialize)]
struct StoredCacheSettings {
    #[serde(default, deserialize_with = "present")]
    period: Option<CleanupPeriod>,
    #[serde(default, deserialize_with = "present")]
    days: Option<NonZeroU32>,
    #[serde(default)]
    automatic: bool,
    #[serde(default)]
    search_folders: Vec<PathBuf>,
    last_run: Option<SystemTime>,
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

impl TryFrom<StoredCacheSettings> for CacheSettings {
    type Error = &'static str;

    fn try_from(saved: StoredCacheSettings) -> Result<Self, Self::Error> {
        let period = match (saved.period, saved.days) {
            (Some(period), None) => period,
            (None, Some(count)) => CleanupPeriod {
                count,
                unit: PeriodUnit::Days,
            },
            _ => return Err("cache settings must contain exactly one of period or days"),
        };
        Ok(Self {
            period,
            automatic: saved.automatic,
            search_folders: saved.search_folders,
            last_run: saved.last_run,
        })
    }
}

impl Default for CacheSettings {
    fn default() -> Self {
        Self {
            period: CleanupPeriod {
                count: NonZeroU32::new(7).unwrap(),
                unit: PeriodUnit::Days,
            },
            automatic: false,
            search_folders: Vec::new(),
            last_run: None,
        }
    }
}

impl CacheSettings {
    pub fn automatic_delay(&self, now: SystemTime) -> Option<Duration> {
        if !self.automatic {
            return None;
        }
        let elapsed = self.last_run.map_or(DAY, |last| {
            now.duration_since(last).unwrap_or(Duration::ZERO)
        });
        Some(DAY.saturating_sub(elapsed))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CacheKind {
    Rust,
    GoBuild,
    GoModules,
    Docker,
    Xcode,
}

impl CacheKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Rust => "Rust build files",
            Self::GoBuild => "Go build cache",
            Self::GoModules => "Go module cache",
            Self::Docker => "Docker build cache",
            Self::Xcode => "Xcode DerivedData",
        }
    }
}

#[derive(Debug)]
pub struct Candidate {
    pub kind: CacheKind,
    pub location: String,
    pub bytes: u64,
    pub last_used: Option<SystemTime>,
    target: Target,
    cutoff: SystemTime,
}

#[derive(Debug)]
enum Target {
    Directory(DirectoryCache),
    GoBuild(GoBuildCache),
    Docker { endpoint: String, ids: Vec<String> },
}

pub struct CacheScan {
    tools: CacheTools,
    pub settings: CacheSettings,
    pub recent_folders: Vec<PathBuf>,
}

impl CacheScan {
    pub fn new(tools: CacheTools, settings: CacheSettings, recent_folders: Vec<PathBuf>) -> Self {
        Self {
            tools,
            settings,
            recent_folders,
        }
    }

    pub fn scan(&self, now: SystemTime, mut progress: impl FnMut(CacheKind)) -> Vec<Candidate> {
        let mut candidates = Vec::new();
        let Some(cutoff) = self.settings.period.cutoff(now) else {
            return candidates;
        };
        progress(CacheKind::Rust);
        let mut running = None;
        self.visit_rust_caches(|path| {
            if let Some(candidate) = Self::directory_candidate(DirectoryKind::Rust, path, cutoff)
                && running
                    .get_or_insert_with(RunningCachePrograms::read)
                    .as_ref()
                    .is_ok_and(|programs| !cache_has_running_program(programs, path))
            {
                candidates.push(candidate);
            }
        });

        progress(CacheKind::GoBuild);
        if let Some(go) = self.tools.go() {
            if let Some(build) = go.build
                && let Some(go_cutoff) = go_cutoff(cutoff)
                && let Ok(Some((bytes, last_used))) = measure_go_build(&build, go_cutoff)
            {
                candidates.push(Candidate {
                    kind: CacheKind::GoBuild,
                    location: build.path().display().to_string(),
                    bytes,
                    last_used: Some(last_used),
                    target: Target::GoBuild(build),
                    cutoff: go_cutoff,
                });
            }
            progress(CacheKind::GoModules);
            if let Some(path) = go.modules {
                candidates.extend(Self::directory_candidate(
                    DirectoryKind::GoModules,
                    &path,
                    cutoff,
                ));
            }
        }

        progress(CacheKind::Docker);
        if let Some(docker) = DockerEngine::current(&self.tools) {
            candidates.extend(docker_candidate(&docker, cutoff));
        }

        progress(CacheKind::Xcode);
        xcode_caches(self.tools.home(), |path| {
            candidates.extend(Self::directory_candidate(
                DirectoryKind::Xcode,
                path,
                cutoff,
            ));
        });
        candidates.sort_by(|a, b| (a.kind, &a.location).cmp(&(b.kind, &b.location)));
        candidates
    }

    fn visit_rust_caches(&self, visit: impl FnMut(&Path)) {
        let home = self.tools.home();
        let added = &self.settings.search_folders;
        let mut seen = HashSet::new();
        #[cfg(target_os = "macos")]
        {
            let Ok(mounts) = fief_external::macos_mounts::mount_points() else {
                return;
            };
            let search = rust_search::RustSearch::new(home, mounts);
            let roots = search
                .roots(&self.recent_folders, added)
                .filter(|&path| seen.insert(path));
            rust_caches(
                roots,
                RUST_SEARCH_DEPTH,
                |path| search.may_descend(path),
                visit,
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            let roots = std::iter::once(home)
                .chain(
                    self.recent_folders
                        .iter()
                        .chain(added)
                        .map(PathBuf::as_path),
                )
                .filter(|&path| seen.insert(path));
            rust_caches(roots, RUST_SEARCH_DEPTH, |_| true, visit);
        }
    }

    fn directory_candidate(
        kind: DirectoryKind,
        path: &Path,
        cutoff: SystemTime,
    ) -> Option<Candidate> {
        let cache = DirectoryCache::identify(kind, path)?;
        let usage = measure_directory(&cache, cutoff)?;
        let kind = match kind {
            DirectoryKind::Rust => CacheKind::Rust,
            DirectoryKind::GoModules => CacheKind::GoModules,
            DirectoryKind::Xcode => CacheKind::Xcode,
        };
        (usage.bytes > 0).then(|| Candidate {
            kind,
            location: path.display().to_string(),
            bytes: usage.bytes,
            last_used: usage.last_used,
            target: Target::Directory(cache),
            cutoff,
        })
    }

    pub fn prepare_delete(
        &self,
        candidate: Candidate,
        now: SystemTime,
    ) -> Option<PreparedDeletion> {
        let mut cutoff = self.settings.period.cutoff(now)?;
        if candidate.kind == CacheKind::GoBuild {
            cutoff = go_cutoff(cutoff)?;
        }
        let cutoff = cutoff.min(candidate.cutoff);
        self.prepare_delete_before(candidate, now, cutoff)
    }

    pub fn prepare_automatic_delete(
        &self,
        candidate: Candidate,
        now: SystemTime,
    ) -> Option<PreparedDeletion> {
        let cutoff = candidate.cutoff;
        self.prepare_delete_before(candidate, now, cutoff)
    }

    fn prepare_delete_before(
        &self,
        candidate: Candidate,
        now: SystemTime,
        cutoff: SystemTime,
    ) -> Option<PreparedDeletion> {
        let target = match candidate.target {
            Target::Directory(cache) => {
                let current = DirectoryCache::identify(cache.kind, &cache.path)?;
                if !cache.same_directory(&current) || cache.project != current.project {
                    return None;
                }
                if cache.kind == DirectoryKind::GoModules
                    && self.tools.go()?.modules.as_deref() != Some(&cache.path)
                {
                    return None;
                }
                let locks = current.lock_for_cleanup()?;
                let usage = measure_directory(&current, cutoff)?;
                if usage.bytes == 0 {
                    return None;
                }
                DeletionTarget::Directory {
                    cache: current,
                    usage,
                    cleanup: locks,
                }
            }
            Target::GoBuild(cache) => DeletionTarget::GoBuild(cache),
            Target::Docker { endpoint, ids } => {
                let engine = DockerEngine::current(&self.tools)?;
                if engine.endpoint() != endpoint {
                    return None;
                }
                docker_until(now, cutoff)?;
                DeletionTarget::Docker { engine, ids }
            }
        };
        Some(PreparedDeletion {
            tools: self.tools.clone(),
            kind: candidate.kind,
            location: candidate.location,
            target,
            cutoff,
        })
    }
}

enum DeletionTarget {
    Directory {
        cache: DirectoryCache,
        usage: DirectoryUsage,
        cleanup: DirectoryCleanup,
    },
    GoBuild(GoBuildCache),
    Docker {
        engine: DockerEngine,
        ids: Vec<String>,
    },
}

pub struct PreparedDeletion {
    tools: CacheTools,
    kind: CacheKind,
    location: String,
    target: DeletionTarget,
    cutoff: SystemTime,
}

impl PreparedDeletion {
    pub fn delete_automatically(
        mut self,
        period: CleanupPeriod,
        now: SystemTime,
    ) -> Option<DeletionResult> {
        let mut cutoff = period.cutoff(now)?;
        if self.kind == CacheKind::GoBuild {
            cutoff = go_cutoff(cutoff)?;
        }
        if cutoff < self.cutoff
            && let DeletionTarget::Directory { cache, usage, .. } = &mut self.target
            && cache.kind != DirectoryKind::GoModules
        {
            *usage = measure_directory(cache, cutoff)?;
        }
        self.cutoff = cutoff;
        Some(self.delete())
    }

    pub fn delete(self) -> DeletionResult {
        let (bytes, error) = match self.target {
            DeletionTarget::Directory {
                cache,
                usage,
                cleanup,
            } => {
                let remove = match cache.kind {
                    DirectoryKind::GoModules => match measure_directory(&cache, self.cutoff) {
                        Some(current) if current.bytes > 0 => self
                            .tools
                            .clean_go_modules(&cache)
                            .map(|removed| removed.then_some(current.bytes))
                            .map_err(Into::into),
                        _ => Ok(None),
                    },
                    DirectoryKind::Rust => cache.remove_tree(
                        &usage,
                        cleanup,
                        |time| time < self.cutoff,
                        || {
                            RunningCachePrograms::read()
                                .map(|programs| !cache_has_running_program(&programs, &cache.path))
                        },
                    ),
                    DirectoryKind::Xcode => {
                        cache.remove_tree(&usage, cleanup, |time| time < self.cutoff, || Ok(true))
                    }
                };
                match remove {
                    Ok(bytes) => (bytes, None),
                    Err(error) => (error.freed_bytes, Some(error.error)),
                }
            }
            DeletionTarget::GoBuild(cache) => delete_go_build(&cache, self.cutoff),
            DeletionTarget::Docker { engine, ids } => {
                let report = engine.prune(|| docker_until(SystemTime::now(), self.cutoff), &ids);
                (report.bytes, report.error)
            }
        };
        DeletionResult {
            kind: self.kind,
            location: self.location,
            bytes,
            error,
        }
    }
}

pub struct DeletionResult {
    kind: CacheKind,
    location: String,
    bytes: Option<u64>,
    error: Option<io::Error>,
}

#[derive(Default)]
pub struct CleanupReport {
    pub deleted: BTreeMap<CacheKind, u64>,
    pub skipped: usize,
    pub errors: Vec<String>,
}

impl CleanupReport {
    pub fn record(&mut self, result: DeletionResult) {
        if let Some(bytes) = result.bytes {
            let sum = self.deleted.entry(result.kind).or_default();
            *sum = sum.saturating_add(bytes);
        }
        if let Some(error) = result.error {
            self.errors.push(format!("{} — {error}", result.location));
        } else if result.bytes.is_none() {
            self.skipped += 1;
        }
    }
}

fn measure_directory(cache: &DirectoryCache, cutoff: SystemTime) -> Option<DirectoryUsage> {
    let usage = cache.measure(|time| time < cutoff)?;
    usage.last_used.is_some().then_some(usage)
}

fn cache_has_running_program(programs: &RunningCachePrograms, root: &Path) -> bool {
    programs.paths().iter().any(|path| path.starts_with(root))
}

fn go_cutoff(cutoff: SystemTime) -> Option<SystemTime> {
    cutoff.checked_sub(GO_MTIME_GRANULARITY)
}

fn measure_go_build(
    cache: &GoBuildCache,
    cutoff: SystemTime,
) -> io::Result<Option<(u64, SystemTime)>> {
    let mut bytes = 0u64;
    let mut last_used = None;
    cache.visit_entries(|entry| {
        if let Some((size, used)) = entry.measure(|time| time < cutoff)? {
            bytes = bytes.saturating_add(size);
            last_used = last_used.max(Some(used));
        }
        Ok(())
    })?;
    Ok(last_used.map(|last_used| (bytes, last_used)))
}

fn delete_go_build(cache: &GoBuildCache, cutoff: SystemTime) -> (Option<u64>, Option<io::Error>) {
    let mut bytes = None;
    let result = cache.visit_entries(|entry| {
        let Some((size, _)) = entry.measure(|time| time < cutoff)? else {
            return Ok(());
        };
        let (freed, error) = match entry.remove(size, |time| time < cutoff) {
            Ok(bytes) => (bytes, None),
            Err(error) => (error.freed_bytes, Some(error.error)),
        };
        if let Some(freed) = freed {
            bytes = Some(bytes.unwrap_or(0u64).saturating_add(freed));
        }
        error.map_or(Ok(()), Err)
    });
    (bytes, result.err())
}

fn docker_until(now: SystemTime, cutoff: SystemTime) -> Option<Duration> {
    let age = now.duration_since(cutoff).ok()?;
    let seconds = age.as_secs().checked_add(1)?;
    (seconds <= i64::MAX as u64 / 1_000_000_000).then(|| Duration::from_secs(seconds))
}

fn docker_candidate(docker: &DockerEngine, cutoff: SystemTime) -> Option<Candidate> {
    let started = SystemTime::now();
    let records = docker.disk_usage(docker_until(started, cutoff)?)?;
    let finished = SystemTime::now();
    let mut exact_times = None;
    let mut ids = Vec::new();
    let mut bytes = 0u64;
    let mut last_used = None;
    for record in records {
        let used = docker_last_used(&record, cutoff, started, finished, |id| {
            exact_times
                .get_or_insert_with(|| docker.last_used_times())
                .as_ref()?
                .get(id)
                .copied()
        });
        if let Some(used) = used {
            bytes = bytes.saturating_add(record.bytes);
            last_used = last_used.max(Some(used));
            ids.push(record.id);
        }
    }
    (bytes > 0).then(|| Candidate {
        kind: CacheKind::Docker,
        location: "Local Docker engine".into(),
        bytes,
        last_used,
        target: Target::Docker {
            endpoint: docker.endpoint().to_owned(),
            ids,
        },
        cutoff,
    })
}

fn docker_last_used(
    record: &DockerCache,
    cutoff: SystemTime,
    started: SystemTime,
    finished: SystemTime,
    exact: impl FnOnce(&str) -> Option<SystemTime>,
) -> Option<SystemTime> {
    if !record.reclaimable
        || record.shared
        || matches!(record.kind.as_str(), "internal" | "frontend")
    {
        return None;
    }
    let age = record.last_used.as_ref()?;
    let latest = finished.checked_sub(age.start)?;
    if latest < cutoff {
        return Some(latest);
    }
    let earliest = started.checked_sub(age.end)?;
    if earliest >= cutoff {
        return None;
    }
    exact(&record.id).filter(|used| *used < cutoff)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, fs, time::UNIX_EPOCH};

    use std::{fs::File, os::unix::fs::PermissionsExt};

    struct TempDirectory(PathBuf);

    impl TempDirectory {
        fn new() -> Self {
            let dir = env::temp_dir().join(format!("fief-cache-test-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&dir).unwrap();
            Self(dir.canonicalize().unwrap())
        }
    }

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn old_target(root: &Path, old: SystemTime) -> PathBuf {
        let target = root.join("target");
        fs::create_dir_all(target.join("debug")).unwrap();
        for (name, contents) in [
            (
                "CACHEDIR.TAG",
                "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
            ),
            (".rustc_info.json", "{}"),
            ("debug/.cargo-lock", ""),
            ("debug/.cargo-build-lock", ""),
            ("debug/artifact", "cache"),
        ] {
            write_old(&target.join(name), contents, old);
        }
        for dir in [target.join("debug"), target.clone()] {
            File::open(dir).unwrap().set_modified(old).unwrap();
        }
        target
    }

    fn write_old(path: &Path, contents: &str, time: SystemTime) {
        fs::write(path, contents).unwrap();
        File::open(path)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(time)
                    .set_accessed(time - Duration::from_secs(1)),
            )
            .unwrap();
    }

    #[test]
    fn rust_scan_finds_home_cache_once_with_or_without_an_explicit_home_root() {
        let temp = TempDirectory::new();
        let now = SystemTime::now() + DAY * 8;
        let target = old_target(&temp.0.join("proj"), now - DAY * 8);
        let mut scan = CacheScan::new(
            CacheTools::new(temp.0.clone(), vec![]),
            CacheSettings::default(),
            vec![],
        );

        let assert_only_home_cache = |scan: &CacheScan| {
            let candidates = scan.scan(now, |_| {});
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].kind, CacheKind::Rust);
            assert_eq!(candidates[0].location, target.display().to_string());
        };
        assert_only_home_cache(&scan);
        scan.recent_folders.push(temp.0.clone());
        assert_only_home_cache(&scan);
        scan.settings.search_folders.push(temp.0.clone());
        assert_only_home_cache(&scan);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rust_scan_requires_an_added_folder_to_search_documents() {
        let temp = TempDirectory::new();
        let now = SystemTime::now() + DAY * 8;
        let home_target = old_target(&temp.0.join("proj"), now - DAY * 8);
        let project = temp.0.join("Documents/x");
        let protected_target = old_target(&project, now - DAY * 8);
        let mut scan = CacheScan::new(
            CacheTools::new(temp.0.clone(), vec![]),
            CacheSettings::default(),
            vec![],
        );

        let locations = |scan: &CacheScan| {
            scan.scan(now, |_| {})
                .into_iter()
                .map(|candidate| candidate.location)
                .collect::<Vec<_>>()
        };
        let home_location = home_target.display().to_string();
        assert_eq!(locations(&scan), std::slice::from_ref(&home_location));
        scan.recent_folders.push(project.clone());
        assert_eq!(locations(&scan), std::slice::from_ref(&home_location));
        scan.settings.search_folders.push(project);
        assert_eq!(
            locations(&scan),
            [protected_target.display().to_string(), home_location]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn added_search_folders_still_exclude_media_and_app_data() {
        let temp = TempDirectory::new();
        let home = &temp.0;
        let now = SystemTime::now() + DAY * 8;
        for folder in [
            "Music/Music",
            "Music/iTunes",
            "Movies/TV",
            "Library/Containers",
            "Library/Group Containers",
            "Pictures/Photos.photoslibrary",
        ] {
            old_target(&home.join(folder).join("project"), now - DAY * 8);
            let parent = Path::new(folder).parent().unwrap();
            let project = home.join(folder).join("project");
            let allowed = old_target(&home.join(parent).join("safe"), now - DAY * 8);
            let scan = CacheScan::new(
                CacheTools::new(home.clone(), vec![]),
                CacheSettings {
                    search_folders: vec![home.join(parent), project],
                    ..CacheSettings::default()
                },
                vec![],
            );
            let mut found = Vec::new();
            scan.visit_rust_caches(|path| found.push(path.to_owned()));
            assert_eq!(found, [allowed], "{folder}");
        }
    }

    #[test]
    fn rust_age_cutoff_uses_the_newest_cargo_change_or_modification() {
        use std::os::unix::fs::MetadataExt;

        let temp = TempDirectory::new();
        let old = SystemTime::now() - DAY;
        let target = old_target(&temp.0.join("measurable"), old);
        let unknown = old_target(&temp.0.join("unknown"), old);
        fs::remove_file(unknown.join(".rustc_info.json")).unwrap();
        File::open(unknown).unwrap().set_modified(old).unwrap();
        let scan = CacheScan::new(
            CacheTools::new(temp.0.clone(), vec![]),
            CacheSettings::default(),
            vec![temp.0.clone()],
        );
        let artifact = File::open(target.join(".rustc_info.json")).unwrap();
        let metadata = artifact.metadata().unwrap();
        let changed =
            UNIX_EPOCH + Duration::new(metadata.ctime() as u64, metadata.ctime_nsec() as u32);
        let at_cutoff = changed + DAY * 7;
        let after_cutoff = at_cutoff + Duration::from_secs(1);
        assert!(scan.scan(at_cutoff, |_| {}).is_empty());
        let candidates = scan.scan(after_cutoff, |_| {});
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].last_used, Some(changed));

        File::open(target.join("debug/artifact"))
            .unwrap()
            .set_modified(changed + Duration::from_secs(1))
            .unwrap();
        assert!(scan.scan(after_cutoff, |_| {}).is_empty());
    }

    #[test]
    fn a_running_cache_program_with_old_timestamps_blocks_scan_and_deletion() {
        use std::{
            io,
            process::{Command, Stdio},
        };

        const WAIT_FOR_STDIN: &str = "FIEF_CACHE_TEST_WAIT_FOR_STDIN";
        if env::var_os(WAIT_FOR_STDIN).is_some() {
            io::copy(&mut io::stdin().lock(), &mut io::sink()).unwrap();
            return;
        }

        let temp = TempDirectory::new();
        let now = SystemTime::now() + DAY * 8;
        let old = now - DAY * 8;
        let target = old_target(&temp.0.join("project"), old);
        let binary = target.join("debug/bin");
        fs::copy(env::current_exe().unwrap(), &binary).unwrap();
        let file = File::open(&binary).unwrap();
        let old_times = fs::FileTimes::new()
            .set_modified(old)
            .set_accessed(old - Duration::from_secs(1));
        file.set_times(old_times).unwrap();
        File::open(target.join("debug"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let scan = CacheScan::new(
            CacheTools::new(temp.0.clone(), vec![]),
            CacheSettings::default(),
            vec![temp.0.clone()],
        );
        let candidate = scan.scan(now, |_| {}).pop().unwrap();
        let prepared = scan.prepare_delete(candidate, now).unwrap();
        let mut child = Command::new(&binary)
            .args([
                "--exact",
                "developer_caches::tests::a_running_cache_program_with_old_timestamps_blocks_scan_and_deletion",
            ])
            .env(WAIT_FOR_STDIN, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        file.set_times(old_times).unwrap();
        let candidates = scan.scan(now, |_| {});
        let mut report = CleanupReport::default();
        report.record(prepared.delete());
        assert!(child.wait().unwrap().success());

        assert!(candidates.is_empty());
        assert_eq!(report.skipped, 1);
        assert!(report.errors.is_empty());
        assert!(binary.is_file());
        file.set_times(old_times).unwrap();
        assert_eq!(scan.scan(now, |_| {}).len(), 1);
    }

    #[test]
    fn automatic_rust_deletion_rechecks_use_time_against_the_new_retention() {
        let temp = TempDirectory::new();
        let now = SystemTime::now() + DAY * 8;
        let target = old_target(&temp.0.join("project"), now - DAY * 12);
        let scan = CacheScan::new(
            CacheTools::new(temp.0.clone(), vec![]),
            CacheSettings::default(),
            vec![temp.0.clone()],
        );
        let prepare = || {
            scan.prepare_automatic_delete(scan.scan(now, |_| {}).pop().unwrap(), now)
                .unwrap()
        };
        assert!(
            prepare()
                .delete_automatically(
                    CleanupPeriod {
                        count: NonZeroU32::new(10).unwrap(),
                        unit: PeriodUnit::Days
                    },
                    now
                )
                .is_none()
        );
        assert!(target.exists());
        let mut report = CleanupReport::default();
        report.record(
            prepare()
                .delete_automatically(CacheSettings::default().period, now)
                .unwrap(),
        );
        assert!(report.deleted.contains_key(&CacheKind::Rust));
        assert!(report.errors.is_empty());
        assert!(!target.join("debug/artifact").exists());
        assert!(target.join("debug/.cargo-lock").is_file());
        assert!(scan.scan(now, |_| {}).is_empty());
    }

    #[test]
    fn docker_selection_matches_default_prune() {
        let ready = DockerCache {
            id: "abc".into(),
            bytes: 123,
            last_used: Some(
                DAY * 8 - Duration::from_secs(1800)..DAY * 9 - Duration::from_secs(1800),
            ),
            reclaimable: true,
            shared: false,
            kind: "regular".into(),
        };
        let now = UNIX_EPOCH + DAY * 20;
        let cutoff = now - DAY * 7;
        let select = |record: &DockerCache| {
            docker_last_used(record, cutoff, now, now, |_| {
                panic!("an unambiguous last-use time should not need an engine lookup")
            })
        };
        assert!(select(&ready).is_some());
        let recent = DockerCache {
            last_used: Some(DAY * 4..DAY * 5),
            ..ready.clone()
        };
        assert_eq!(select(&recent), None);
        let ambiguous = DockerCache {
            last_used: Some(
                DAY * 7 - Duration::from_secs(1800)..DAY * 8 - Duration::from_secs(1800),
            ),
            ..ready.clone()
        };
        let exact = cutoff - Duration::from_secs(1);
        assert_eq!(
            docker_last_used(&ambiguous, cutoff, now, now, |id| {
                assert_eq!(id, "abc");
                Some(exact)
            }),
            Some(exact)
        );
        assert_eq!(
            docker_last_used(&ambiguous, cutoff, now, now, |_| Some(cutoff)),
            None
        );
        assert_eq!(
            docker_last_used(&ambiguous, cutoff, now, now, |_| None),
            None
        );
        for record in [
            DockerCache {
                shared: true,
                ..ready.clone()
            },
            DockerCache {
                reclaimable: false,
                ..ready.clone()
            },
            DockerCache {
                kind: "internal".into(),
                ..ready.clone()
            },
            DockerCache {
                kind: "frontend".into(),
                ..ready.clone()
            },
            DockerCache {
                last_used: None,
                ..ready
            },
        ] {
            assert_eq!(select(&record), None);
        }
    }

    fn old_go_modules(temp: &TempDirectory, old: SystemTime) -> (CacheScan, PathBuf) {
        let modules = temp.0.join("modules");
        let download = modules.join("cache/download");
        let versions = download.join("example.org/lib/@v");
        fs::create_dir_all(&versions).unwrap();
        let module = versions.join("v1.0.0.mod");
        write_old(&module, "module example.org/lib", old);
        for dir in [
            &versions,
            &download.join("example.org/lib"),
            &download.join("example.org"),
            &download,
            &modules.join("cache"),
            &modules,
        ] {
            File::open(dir).unwrap().set_modified(old).unwrap();
        }
        let go = temp.0.join("go");
        let metadata = serde_json::json!({"GOCACHE": "", "GOMODCACHE": modules});
        fs::write(
            &go,
            format!(
                r#"#!/bin/sh
case "$1" in
    env) printf '%s\n' '{metadata}' ;;
    clean)
        test "$#" -eq 2 && test "$2" = '-modcache' &&
            test "$GOMODCACHE" = "$PWD/modules" && /bin/mv modules cleaned ;;
esac
"#
            ),
        )
        .unwrap();
        fs::set_permissions(go, fs::Permissions::from_mode(0o700)).unwrap();
        let scan = CacheScan::new(
            CacheTools::new(temp.0.clone(), vec![temp.0.clone()]),
            CacheSettings::default(),
            vec![],
        );
        (scan, module)
    }

    #[test]
    fn go_module_cleanup_requires_an_access_file() {
        let temp = TempDirectory::new();
        let now = SystemTime::now() + DAY * 8;
        let old = now - DAY * 9;
        let (scan, module) = old_go_modules(&temp, old);
        let versions = module.parent().unwrap();
        let archive = versions.join("v1.0.0.zip");
        fs::rename(&module, &archive).unwrap();
        File::open(versions).unwrap().set_modified(old).unwrap();
        assert!(scan.scan(now, |_| {}).is_empty());

        fs::rename(&archive, &module).unwrap();
        File::open(versions).unwrap().set_modified(old).unwrap();
        let candidate = scan.scan(now, |_| {}).pop().unwrap();
        let bytes = candidate.bytes;
        let mut report = CleanupReport::default();
        report.record(scan.prepare_delete(candidate, now).unwrap().delete());
        assert_eq!(report.deleted.get(&CacheKind::GoModules), Some(&bytes));
        assert!(report.errors.is_empty());
        assert!(!temp.0.join("modules").exists());
    }

    fn assert_read_cache_is_not_deleted(kind: CacheKind, automatic: bool) {
        let temp = TempDirectory::new();
        let now = SystemTime::now() + DAY * 8;
        let old = now - DAY * 9;
        let (scan, access_file) = match kind {
            CacheKind::Rust => {
                let target = old_target(&temp.0.join("project"), old);
                let scan = CacheScan::new(
                    CacheTools::new(temp.0.clone(), vec![]),
                    CacheSettings::default(),
                    vec![],
                );
                (scan, target.join(".rustc_info.json"))
            }
            CacheKind::GoModules => old_go_modules(&temp, old),
            _ => unreachable!(),
        };
        let candidate = || {
            let mut candidates = scan.scan(now, |_| {});
            assert_eq!(candidates.len(), 1);
            let candidate = candidates.pop().unwrap();
            assert_eq!(candidate.kind, kind);
            candidate
        };
        let prepare = |candidate| {
            if automatic {
                scan.prepare_automatic_delete(candidate, now)
            } else {
                scan.prepare_delete(candidate, now)
            }
        };
        let read = || {
            assert!(!fs::read(&access_file).unwrap().is_empty());
            let metadata = fs::metadata(&access_file).unwrap();
            let accessed = metadata.accessed().unwrap();
            assert!(accessed >= metadata.modified().unwrap());
            assert!(accessed < scan.settings.period.cutoff(now).unwrap());
        };

        let prepared = prepare(candidate()).unwrap();
        read();
        let mut report = CleanupReport::default();
        report.record(if automatic {
            prepared
                .delete_automatically(scan.settings.period, now)
                .unwrap()
        } else {
            prepared.delete()
        });
        assert_eq!(report.skipped, 1);
        assert!(report.deleted.is_empty());
        assert!(report.errors.is_empty());

        let listed = candidate();
        read();
        assert!(prepare(listed).is_none());
        assert!(access_file.is_file());
    }

    #[test]
    fn manual_rust_cleanup_keeps_a_cache_read_after_listing() {
        assert_read_cache_is_not_deleted(CacheKind::Rust, false);
    }

    #[test]
    fn automatic_rust_cleanup_keeps_a_cache_read_after_listing() {
        assert_read_cache_is_not_deleted(CacheKind::Rust, true);
    }

    #[test]
    fn manual_go_module_cleanup_keeps_a_cache_read_after_listing() {
        assert_read_cache_is_not_deleted(CacheKind::GoModules, false);
    }

    #[test]
    fn automatic_go_module_cleanup_keeps_a_cache_read_after_listing() {
        assert_read_cache_is_not_deleted(CacheKind::GoModules, true);
    }

    #[test]
    fn go_build_cleanup_accounts_for_modification_time_granularity() {
        let temp = TempDirectory::new();
        let cache = temp.0.join("build-cache");
        let shard = cache.join("aa");
        fs::create_dir_all(&shard).unwrap();
        fs::write(
            cache.join("README"),
            "This directory holds cached build artifacts from the Go build system.",
        )
        .unwrap();
        let now = SystemTime::now();
        let artifact = shard.join(format!("{}-a", "a".repeat(64)));
        write_old(&artifact, "stale", now - GO_MTIME_GRANULARITY * 3);
        let within_margin = shard.join(format!("aa{}-a", "b".repeat(62)));
        write_old(
            &within_margin,
            "near cutoff",
            now - GO_MTIME_GRANULARITY - Duration::from_secs(30 * 60),
        );
        let go = temp.0.join("go");
        let metadata = serde_json::json!({"GOCACHE": cache, "GOMODCACHE": ""});
        fs::write(&go, format!("#!/bin/sh\nprintf '%s\\n' '{metadata}'\n")).unwrap();
        fs::set_permissions(go, fs::Permissions::from_mode(0o700)).unwrap();
        let scan = CacheScan::new(
            CacheTools::new(temp.0.clone(), vec![temp.0.clone()]),
            CacheSettings {
                period: CleanupPeriod {
                    count: NonZeroU32::MIN,
                    unit: PeriodUnit::Hours,
                },
                ..CacheSettings::default()
            },
            vec![],
        );
        let mut candidates = scan.scan(now, |_| {});
        assert_eq!(candidates.len(), 1);
        let candidate = candidates.pop().unwrap();
        assert_eq!(candidate.kind, CacheKind::GoBuild);
        assert_eq!(candidate.bytes, 5);
        let mut report = CleanupReport::default();
        report.record(scan.prepare_delete(candidate, now).unwrap().delete());
        assert_eq!(report.deleted.get(&CacheKind::GoBuild), Some(&5));
        assert!(report.errors.is_empty());
        assert!(!artifact.exists());
        assert!(within_margin.exists());
        assert!(scan.scan(now, |_| {}).is_empty());
    }

    #[test]
    fn go_build_report_keeps_deleted_bytes_when_a_later_entry_fails() {
        let temp = TempDirectory::new();
        let shard_dirs = ["aa", "bb"].map(|name| temp.0.join(name));
        for shard in &shard_dirs {
            fs::create_dir(shard).unwrap();
        }
        fs::write(
            temp.0.join("README"),
            "This directory holds cached build artifacts from the Go build system.",
        )
        .unwrap();
        let shards: Vec<_> = fs::read_dir(&temp.0)
            .unwrap()
            .map(Result::unwrap)
            .filter(|entry| entry.file_type().unwrap().is_dir())
            .map(|entry| entry.path())
            .collect();
        let first = &shards[0];
        let second = &shards[1];
        let old = SystemTime::now() - DAY * 10;
        let path = first.join(format!(
            "{}{}-a",
            first.file_name().unwrap().to_str().unwrap(),
            "1".repeat(62)
        ));
        write_old(&path, "stale", old);
        let cache = GoBuildCache::open(&temp.0).unwrap();
        let bad_entry = second.join(format!(
            "{}{}-d",
            second.file_name().unwrap().to_str().unwrap(),
            "2".repeat(62)
        ));
        fs::create_dir(&bad_entry).unwrap();
        let fifo = std::ffi::CString::new(
            bad_entry
                .join("unexpected-fifo")
                .as_os_str()
                .as_encoded_bytes(),
        )
        .unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let (bytes, error) = delete_go_build(&cache, SystemTime::now() + DAY);
        let mut report = CleanupReport::default();
        report.record(DeletionResult {
            kind: CacheKind::GoBuild,
            location: "Go".into(),
            bytes,
            error,
        });
        assert!(!path.exists());
        assert_eq!(report.deleted.get(&CacheKind::GoBuild), Some(&5));
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.skipped, 0);
    }

    #[test]
    fn directory_cleanup_report_records_both_freed_bytes_and_the_error() {
        let mut report = CleanupReport::default();
        report.record(DeletionResult {
            kind: CacheKind::Rust,
            location: "/project/target".into(),
            bytes: Some(512),
            error: Some(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
        });

        assert_eq!(report.deleted.get(&CacheKind::Rust), Some(&512));
        assert_eq!(report.errors, ["/project/target — denied"]);
        assert_eq!(report.skipped, 0);
    }

    #[test]
    fn default_threshold_and_daily_schedule_include_the_boundaries() {
        let now = UNIX_EPOCH + DAY * 20;
        let mut settings = CacheSettings::default();
        assert_eq!(settings.period.cutoff(now), Some(now - DAY * 7));
        assert_eq!(settings.automatic_delay(now), None);
        settings.automatic = true;
        assert_eq!(settings.automatic_delay(now), Some(Duration::ZERO));
        settings.last_run = Some(now);
        assert_eq!(settings.automatic_delay(now), Some(DAY));
        assert_eq!(
            settings.automatic_delay(now + DAY - Duration::from_secs(1)),
            Some(Duration::from_secs(1))
        );
        assert_eq!(settings.automatic_delay(now + DAY), Some(Duration::ZERO));
        assert_eq!(
            settings.automatic_delay(now + DAY * 2),
            Some(Duration::ZERO)
        );
        assert_eq!(settings.automatic_delay(now - DAY), Some(DAY));
        settings.period.count = NonZeroU32::MIN;
        assert_eq!(settings.period.cutoff(now), Some(now - DAY));
    }
}
