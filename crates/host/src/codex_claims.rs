use crate::{lock, session::FOREGROUND_POLL_INTERVAL};
use fief_core::protocol::SessionId;
use fief_external::codex::{
    Candidate, HeldRollouts, Rollout, RolloutFiles, RolloutObservation, RolloutProbe,
    RolloutSnapshot, Terminal,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Mutex, mpsc::SyncSender},
    time::{Duration, Instant, SystemTime},
};

const CLAIM_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const INPUT_WINDOW: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Owner {
    pid: i32,
    started_at: SystemTime,
    session: SessionId,
}

impl Owner {
    fn is_process(&self, terminal: &Terminal) -> bool {
        self.pid == terminal.pid && self.started_at == terminal.started_at
    }

    fn is_running(&self, rollouts: &RolloutSnapshot) -> bool {
        self.is_process(&rollouts.target) || rollouts.peers.iter().any(|peer| self.is_process(peer))
    }
}

pub(crate) struct CodexClaims {
    claims: Mutex<Registry>,
    terminals: Mutex<TerminalInputs>,
    metadata_wake: SyncSender<()>,
}

struct PollObservation {
    started: Instant,
    observed: Option<RolloutObservation>,
}

#[derive(Default)]
struct Registry {
    owners: HashMap<PathBuf, Owner>,
    checked_at: Option<Instant>,
    shared_files: HashMap<PathBuf, Option<SharedOpen>>,
    previous_complete_start: Option<SystemTime>,
    poll: Option<PollObservation>,
    files: RolloutFiles,
}

#[derive(Clone, Copy)]
struct SharedOpen {
    observed_at: SystemTime,
    previous_absence_at: SystemTime,
}

impl Registry {
    fn prune(&mut self, held: &HeldRollouts) {
        self.owners.retain(|path, _| !held.observed_closed(path));
    }

    fn observe_shared_files(
        &mut self,
        complete_observation: Option<(HashSet<&Path>, SystemTime)>,
        observation_started_at: SystemTime,
    ) {
        let previous_complete_start = self.previous_complete_start.take();
        let Some((paths, observed_at)) = complete_observation else {
            return;
        };
        self.shared_files
            .retain(|path, _| paths.contains(path.as_path()));
        let opened = previous_complete_start.map(|previous_absence_at| SharedOpen {
            observed_at,
            previous_absence_at,
        });
        for path in paths {
            if !self.shared_files.contains_key(path) {
                self.shared_files.insert(path.to_owned(), opened);
            }
        }
        self.previous_complete_start = Some(observation_started_at);
    }

    fn claimed_processes(&self) -> HashSet<(i32, SystemTime)> {
        self.owners
            .values()
            .map(|claim| (claim.pid, claim.started_at))
            .collect()
    }
}

struct TerminalInput {
    session: SessionId,
    inner_pid: Option<i32>,
    times: VecDeque<SystemTime>,
    expired_through: Option<SystemTime>,
}

#[derive(Default)]
struct TerminalInputs {
    by_pid: HashMap<i32, TerminalInput>,
    inner_to_outer: HashMap<i32, i32>,
    recent: HashSet<i32>,
}

impl TerminalInputs {
    fn input(&self, pid: i32) -> Option<&TerminalInput> {
        let outer = self.inner_to_outer.get(&pid);
        self.by_pid.get(&pid).or_else(|| self.by_pid.get(outer?))
    }

    fn remove_inner(&mut self, outer: i32, inner: i32) {
        if self.inner_to_outer.get(&inner) == Some(&outer) {
            self.inner_to_outer.remove(&inner);
        }
    }
}

impl TerminalInput {
    fn received_at(&self, activity_at: SystemTime) -> Option<bool> {
        let end = self.times.partition_point(|&time| time <= activity_at);
        let received =
            end != 0 && activity_at.duration_since(self.times[end - 1]).unwrap() <= INPUT_WINDOW;
        (received || self.expired_through.is_none_or(|end| activity_at > end)).then_some(received)
    }

    fn expire(&mut self, now: SystemTime) {
        while self
            .times
            .front()
            .is_some_and(|&time| time + INPUT_WINDOW < now)
        {
            let through = self.times.pop_front().unwrap() + INPUT_WINDOW;
            self.expired_through = self.expired_through.max(Some(through));
        }
    }

    fn record(&mut self, at: SystemTime) {
        self.expire(at);
        if self.times.back().is_none_or(|&previous| previous <= at) {
            self.times.push_back(at);
        } else {
            let index = self.times.partition_point(|&time| time <= at);
            self.times.insert(index, at);
        }
    }
}

impl CodexClaims {
    pub(crate) fn new(metadata_wake: SyncSender<()>) -> Self {
        Self {
            claims: Mutex::default(),
            terminals: Mutex::default(),
            metadata_wake,
        }
    }

    pub(crate) fn register(&self, pid: i32, session: &SessionId) {
        let mut terminals = lock(&self.terminals);
        terminals.recent.remove(&pid);
        terminals.by_pid.insert(
            pid,
            TerminalInput {
                session: session.clone(),
                inner_pid: None,
                times: VecDeque::new(),
                expired_through: None,
            },
        );
    }

    pub(crate) fn unregister(&self, pid: i32, session: &SessionId) {
        let mut terminals = lock(&self.terminals);
        if let Some(input) = terminals
            .by_pid
            .get(&pid)
            .filter(|input| &input.session == session)
        {
            if let Some(inner_pid) = input.inner_pid {
                terminals.remove_inner(pid, inner_pid);
            }
            terminals.by_pid.remove(&pid);
            terminals.recent.remove(&pid);
        }
    }

    pub(crate) fn set_inner_terminal(&self, pid: i32, session: &SessionId, inner_pid: Option<i32>) {
        let mut terminals = lock(&self.terminals);
        let Some(input) = terminals
            .by_pid
            .get_mut(&pid)
            .filter(|input| &input.session == session)
        else {
            return;
        };
        if input.inner_pid == inner_pid {
            return;
        }
        if let Some(previous) = std::mem::replace(&mut input.inner_pid, inner_pid) {
            terminals.remove_inner(pid, previous);
        }
        if let Some(inner_pid) = inner_pid {
            terminals.inner_to_outer.insert(inner_pid, pid);
        }
    }

    pub(crate) fn record_input(&self, pid: i32, session: &SessionId, at: SystemTime) {
        let mut terminals = lock(&self.terminals);
        if let Some(input) = terminals
            .by_pid
            .get_mut(&pid)
            .filter(|input| &input.session == session)
        {
            input.record(at);
            terminals.recent.insert(pid);
        }
    }

    pub(crate) fn select(
        &self,
        probe: RolloutProbe<'_>,
        session: &SessionId,
        poll_at: Option<Instant>,
    ) -> Option<Rollout> {
        let registry = &mut *lock(&self.claims);
        let had_claims = !registry.owners.is_empty();
        let observation_started_at = SystemTime::now();
        let cached = registry.poll.take().filter(|poll| {
            poll_at.is_some_and(|at| {
                at.saturating_duration_since(poll.started) < FOREGROUND_POLL_INTERVAL
            }) && poll.started.elapsed() < FOREGROUND_POLL_INTERVAL
        });
        let is_new = cached.is_none();
        let mut poll = cached.unwrap_or_else(|| PollObservation {
            started: poll_at.unwrap_or_else(Instant::now),
            observed: probe.observe(registry.claimed_processes()),
        });
        let current = if let Some(observed) = poll.observed.as_mut() {
            let mut fresh_files = RolloutFiles::default();
            let files = if poll_at.is_some() {
                &mut registry.files
            } else {
                &mut fresh_files
            };
            let (held, rollouts) =
                observed.for_probe(probe, |path| registry.owners.contains_key(path), files);
            if is_new {
                registry.observe_shared_files(held.complete_shared_paths(), observation_started_at);
                registry.checked_at = Some(Instant::now());
                registry.prune(&held);
            }
            drop(held);
            rollouts.and_then(|rollouts| {
                self.select_observed(
                    registry,
                    observed,
                    &rollouts,
                    session,
                    observation_started_at,
                )
            })
        } else {
            if is_new {
                registry.observe_shared_files(None, observation_started_at);
            }
            None
        };
        if poll_at.is_some()
            && is_new
            && let Some(observed) = &poll.observed
        {
            registry.files.retain_observed(observed);
        }
        registry.poll = poll_at.map(|_| poll);
        if !had_claims && !registry.owners.is_empty() {
            let _ = self.metadata_wake.try_send(());
        }
        current
    }

    fn select_observed(
        &self,
        registry: &mut Registry,
        observed: &mut RolloutObservation,
        rollouts: &RolloutSnapshot,
        session: &SessionId,
        observation_started_at: SystemTime,
    ) -> Option<Rollout> {
        let (discovered, current) = {
            let mut terminals = lock(&self.terminals);
            let selected = select(rollouts, session, registry, |pid| terminals.input(pid));
            let TerminalInputs { by_pid, recent, .. } = &mut *terminals;
            recent.retain(|pid| {
                let input = by_pid.get_mut(pid).unwrap();
                input.expire(observation_started_at);
                !input.times.is_empty()
            });
            selected
        };
        if !discovered.is_empty() {
            observed.include_claimed_process(
                rollouts.target.pid,
                rollouts.target.started_at,
                &mut registry.files,
            );
        }
        registry.owners.extend(discovered);
        current
    }

    pub(crate) fn time_until_check(&self) -> Option<Duration> {
        let registry = lock(&self.claims);
        if registry.owners.is_empty() {
            return None;
        }
        Some(registry.checked_at.map_or(Duration::ZERO, |checked| {
            CLAIM_CHECK_INTERVAL.saturating_sub(checked.elapsed())
        }))
    }

    pub(crate) fn prune_closed_if_due(&self) {
        let mut registry = lock(&self.claims);
        if registry.owners.is_empty()
            || registry
                .checked_at
                .is_some_and(|last| last.elapsed() < CLAIM_CHECK_INTERVAL)
        {
            return;
        }
        registry.checked_at = Some(Instant::now());
        let observation_started_at = SystemTime::now();
        let held = HeldRollouts::collect(registry.claimed_processes());
        registry.observe_shared_files(
            held.as_ref().and_then(HeldRollouts::complete_shared_paths),
            observation_started_at,
        );
        if let Some(held) = held {
            registry.prune(&held);
        }
        registry.poll = None;
        if registry.owners.is_empty() {
            registry.files = RolloutFiles::default();
        }
    }
}

fn select<'a>(
    rollouts: &RolloutSnapshot,
    session: &SessionId,
    registry: &Registry,
    input_for_pid: impl Fn(i32) -> Option<&'a TerminalInput>,
) -> (Vec<(PathBuf, Owner)>, Option<Rollout>) {
    let claims = &registry.owners;
    if rollouts.direct_count > 1 {
        return (Vec::new(), None);
    }
    let target = &rollouts.target;
    let owner = Owner {
        pid: target.pid,
        started_at: target.started_at,
        session: session.clone(),
    };
    let same_folder: Vec<_> = rollouts
        .peers
        .iter()
        .filter(|peer| peer.folder == target.folder)
        .collect();
    let mut new_claims = Vec::new();
    let mut current: Option<(SystemTime, &Candidate)> = None;
    for candidate in &rollouts.candidates {
        let path = &candidate.rollout.path;
        let claim = claims.get(path);
        let direct = match candidate.terminal_holders.as_slice() {
            [group] if *group == target.group => true,
            [] => false,
            _ => continue,
        };
        let open = if direct {
            None
        } else {
            registry.shared_files.get(path).copied().flatten()
        };
        let activity_at = open.map_or(candidate.modified_at, |open| {
            candidate.modified_at.max(open.observed_at)
        });
        if claim != Some(&owner) {
            let attributed = || {
                let input = |terminal: &Terminal| {
                    let input = input_for_pid(terminal.session_pid?)?;
                    Some((&input.session, input.received_at(activity_at)?))
                };
                same_folder.is_empty()
                    || (input(target) == Some((session, true))
                        && same_folder.iter().all(|peer| {
                            input(peer)
                                .is_some_and(|(other, received)| other == session || !received)
                        }))
            };
            if !direct
                && (rollouts.direct_count != 0
                    || !can_claim_shared(candidate, open, rollouts, session, claims, attributed))
            {
                continue;
            }
            if !direct || claim.is_none_or(|claim| !claim.is_running(rollouts)) {
                new_claims.push((path.clone(), owner.clone()));
            }
        }
        if current.is_none_or(|(previous_activity_at, previous)| {
            (activity_at, path) > (previous_activity_at, &previous.rollout.path)
        }) {
            current = Some((activity_at, candidate));
        }
    }
    (
        new_claims,
        current.map(|(_, candidate)| candidate.rollout.clone()),
    )
}

fn can_claim_shared(
    candidate: &Candidate,
    open: Option<SharedOpen>,
    rollouts: &RolloutSnapshot,
    session: &SessionId,
    claims: &HashMap<PathBuf, Owner>,
    attributed: impl FnOnce() -> bool,
) -> bool {
    let target = &rollouts.target;
    let peers = &rollouts.peers;
    if !candidate.matches_session_format(target)
        || peers
            .iter()
            .any(|peer| candidate.matches_command(peer) && candidate.matches_session_format(peer))
    {
        return false;
    }
    let explicit_resume = candidate.matches_command(target);
    if let Some(claim) = claims.get(&candidate.rollout.path)
        && (claim.is_running(rollouts)
            || (!explicit_resume
                && (&claim.session != session || target.started_at <= claim.started_at)))
    {
        return false;
    }
    if explicit_resume {
        return true;
    }
    let active_since_start = candidate.modified_at >= target.started_at
        || open.is_some_and(|open| open.previous_absence_at >= target.started_at);
    if !candidate.matches_folder(target)
        || !active_since_start
        || peers.iter().any(|peer| {
            peer.folder.is_none()
                || (peer.folder != target.folder
                    && candidate.matches_folder(peer)
                    && !claims.values().any(|claim| claim.is_process(peer)))
        })
    {
        return false;
    }
    attributed()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn select(
        rollouts: &RolloutSnapshot,
        session: &SessionId,
        registry: &Registry,
        inputs: &HashMap<i32, TerminalInput>,
    ) -> (Vec<(PathBuf, Owner)>, Option<Rollout>) {
        super::select(rollouts, session, registry, |pid| inputs.get(&pid))
    }

    const FIRST_ID: &str = "019abcde-f012-7abc-8def-0123456789ab";
    const SECOND_ID: &str = "019abcde-f012-7abc-8def-0123456789ac";
    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(60)
    }

    fn terminal(pid: i32) -> Terminal {
        Terminal {
            pid,
            group: pid,
            session_pid: Some(pid),
            started_at: now() - Duration::from_secs(5),
            folder: Some("/work".into()),
            sessions_dir: Some("/codex/sessions".into()),
            command_id: None,
        }
    }

    fn candidate(id: &str, modified_at: SystemTime) -> Candidate {
        Candidate {
            rollout: Rollout {
                version: None,
                path: Path::new("/codex/sessions").join(format!("rollout-{id}.jsonl")),
                id: Some(id.into()),
            },
            modified_at,
            terminal_holders: vec![],
            matching_folders: vec!["/work".into()],
            codex_tui: true,
        }
    }

    fn input(session: &SessionId, times: Vec<SystemTime>) -> TerminalInput {
        TerminalInput {
            session: session.clone(),
            inner_pid: None,
            times: times.into(),
            expired_through: None,
        }
    }

    fn switch_target(snapshot: &mut RolloutSnapshot) {
        std::mem::swap(&mut snapshot.target, &mut snapshot.peers[0]);
    }

    fn registry_with_claims(claims: Vec<(PathBuf, Owner)>) -> Registry {
        Registry {
            owners: claims.into_iter().collect(),
            ..Registry::default()
        }
    }

    fn picked_conversation() -> RolloutSnapshot {
        let target = terminal(1);
        let before_start = target.started_at - Duration::from_secs(30);
        RolloutSnapshot {
            target,
            peers: vec![],
            candidates: vec![candidate(FIRST_ID, before_start)],
            direct_count: 0,
        }
    }

    fn held_paths(snapshot: &RolloutSnapshot) -> HashSet<&Path> {
        snapshot
            .candidates
            .iter()
            .map(|candidate| candidate.rollout.path.as_path())
            .collect()
    }

    fn observe_at(registry: &mut Registry, paths: HashSet<&Path>, at: SystemTime) {
        registry.observe_shared_files(Some((paths, at)), at);
    }

    #[test]
    fn picked_conversation_is_claimed_by_the_sole_terminal_and_displayed() {
        let session = SessionId("first".into());
        let mut snapshot = picked_conversation();
        let mut registry = Registry::default();
        let recent_write = candidate(SECOND_ID, snapshot.target.started_at);
        observe_at(
            &mut registry,
            HashSet::from([recent_write.rollout.path.as_path()]),
            snapshot.target.started_at,
        );
        snapshot.candidates.push(recent_write);
        observe_at(&mut registry, held_paths(&snapshot), now());

        let (claims, current) = select(&snapshot, &session, &registry, &HashMap::new());
        assert_eq!(claims.len(), 2);
        assert_eq!(current.unwrap().path, snapshot.candidates[0].rollout.path);
    }

    #[test]
    fn picked_conversation_in_a_shared_folder_requires_input_in_one_terminal() {
        let first = SessionId("first".into());
        let second = SessionId("second".into());
        let mut snapshot = picked_conversation();
        snapshot.peers.push(terminal(2));
        let mut registry = Registry::default();
        observe_at(&mut registry, HashSet::new(), snapshot.target.started_at);
        registry.observe_shared_files(
            Some((held_paths(&snapshot), now())),
            now() - Duration::from_secs(2),
        );

        let mut inputs = HashMap::from([(1, input(&first, vec![])), (2, input(&second, vec![]))]);
        assert!(select(&snapshot, &first, &registry, &inputs).1.is_none());
        switch_target(&mut snapshot);
        assert!(select(&snapshot, &second, &registry, &inputs).1.is_none());

        inputs.insert(1, input(&first, vec![now() - Duration::from_secs(1)]));
        assert!(select(&snapshot, &second, &registry, &inputs).1.is_none());
        switch_target(&mut snapshot);
        let (claims, current) = select(&snapshot, &first, &registry, &inputs);
        assert_eq!(claims.len(), 1);
        assert_eq!(current.unwrap().path, snapshot.candidates[0].rollout.path);
    }

    #[test]
    fn shared_folder_input_is_attributed_to_the_inner_terminal() {
        let first = SessionId("first".into());
        let second = SessionId("second".into());
        let snapshot = RolloutSnapshot {
            target: terminal(1),
            peers: vec![terminal(2)],
            candidates: vec![candidate(FIRST_ID, now())],
            direct_count: 0,
        };
        let (wake, _receiver) = std::sync::mpsc::sync_channel(1);
        let claims = CodexClaims::new(wake);
        claims.register(3, &first);
        claims.register(2, &second);
        claims.record_input(3, &first, now() - INPUT_WINDOW);
        let current = || {
            let terminals = lock(&claims.terminals);
            super::select(&snapshot, &first, &Registry::default(), |pid| {
                terminals.input(pid)
            })
            .1
        };
        assert!(current().is_none());
        claims.set_inner_terminal(3, &first, Some(1));
        assert_eq!(current().unwrap().path, snapshot.candidates[0].rollout.path);
        claims.unregister(3, &first);
        assert!(current().is_none());
    }

    #[test]
    fn picked_conversation_held_on_first_observation_is_not_claimed() {
        let session = SessionId("first".into());
        let snapshot = picked_conversation();
        let mut registry = Registry::default();
        observe_at(&mut registry, held_paths(&snapshot), now());
        observe_at(
            &mut registry,
            held_paths(&snapshot),
            now() + Duration::from_secs(1),
        );

        assert!(
            select(&snapshot, &session, &registry, &HashMap::new())
                .1
                .is_none()
        );
    }

    #[test]
    fn picked_conversation_requires_absence_observed_at_or_after_start() {
        let session = SessionId("first".into());
        let snapshot = picked_conversation();
        let mut registry = Registry::default();
        registry.observe_shared_files(
            Some((HashSet::new(), snapshot.target.started_at)),
            snapshot.target.started_at - Duration::from_micros(1),
        );
        observe_at(&mut registry, held_paths(&snapshot), now());

        assert!(
            select(&snapshot, &session, &registry, &HashMap::new())
                .1
                .is_none()
        );
    }

    #[test]
    fn picked_conversation_first_seen_after_an_incomplete_observation_is_not_claimed() {
        let session = SessionId("first".into());
        let snapshot = picked_conversation();
        let mut registry = Registry::default();
        observe_at(&mut registry, HashSet::new(), snapshot.target.started_at);
        registry.observe_shared_files(None, now() - Duration::from_secs(1));
        observe_at(&mut registry, held_paths(&snapshot), now());

        assert!(
            select(&snapshot, &session, &registry, &HashMap::new())
                .1
                .is_none()
        );
    }

    #[test]
    fn picked_conversation_gets_a_new_open_time_after_observed_closure() {
        let session = SessionId("first".into());
        let mut snapshot = picked_conversation();
        let mut registry = Registry::default();
        observe_at(&mut registry, HashSet::new(), snapshot.target.started_at);
        observe_at(&mut registry, held_paths(&snapshot), now());
        assert!(
            select(&snapshot, &session, &registry, &HashMap::new())
                .1
                .is_some()
        );

        snapshot.target.started_at = now() + Duration::from_secs(1);
        observe_at(&mut registry, HashSet::new(), snapshot.target.started_at);
        observe_at(
            &mut registry,
            held_paths(&snapshot),
            now() + Duration::from_secs(2),
        );
        assert!(
            select(&snapshot, &session, &registry, &HashMap::new())
                .1
                .is_some()
        );
    }

    #[test]
    fn sole_terminal_claims_all_eligible_files_and_displays_the_newest() {
        let first = SessionId("first".into());
        let target = terminal(1);
        let old = candidate(FIRST_ID, target.started_at);
        let old_path = old.rollout.path.clone();
        let new = candidate(SECOND_ID, now());
        let new_path = new.rollout.path.clone();
        let stale = candidate("stale", target.started_at - Duration::from_micros(1));
        let mut wrong_origin = candidate("exec", now());
        wrong_origin.codex_tui = false;
        let mut elsewhere = candidate("elsewhere", now());
        elsewhere.matching_folders.clear();
        let snapshot = RolloutSnapshot {
            target,
            peers: vec![],
            candidates: vec![new, old, stale, wrong_origin, elsewhere],
            direct_count: 0,
        };
        let (claims, current) = select(&snapshot, &first, &Registry::default(), &HashMap::new());
        assert_eq!(claims.len(), 2);
        assert!(claims.iter().any(|(path, _)| path == &old_path));
        let current = current.unwrap();
        assert_eq!(current.path, new_path);
        assert_eq!(current.id.unwrap(), SECOND_ID);
    }

    #[test]
    fn a_held_claim_survives_a_second_terminal_and_outlives_its_owner() {
        let first = SessionId("first".into());
        let second = SessionId("second".into());
        let mut snapshot = RolloutSnapshot {
            target: terminal(1),
            peers: vec![],
            candidates: vec![candidate(FIRST_ID, now())],
            direct_count: 0,
        };
        let (claims, _) = select(&snapshot, &first, &Registry::default(), &HashMap::new());
        let registry = registry_with_claims(claims);
        snapshot.peers.push(terminal(2));
        let (new, current) = select(&snapshot, &first, &registry, &HashMap::new());
        assert!(new.is_empty());
        assert_eq!(current.unwrap().id.unwrap(), FIRST_ID);

        switch_target(&mut snapshot);
        snapshot.peers.clear();
        assert!(
            select(&snapshot, &second, &registry, &HashMap::new())
                .1
                .is_none()
        );
    }

    #[test]
    fn a_later_process_in_the_same_tab_requires_a_fresh_attributed_write() {
        let first = SessionId("first".into());
        let second = SessionId("second".into());
        let mut snapshot = RolloutSnapshot {
            target: terminal(1),
            peers: vec![],
            candidates: vec![candidate(FIRST_ID, now())],
            direct_count: 0,
        };
        let (claims, _) = select(&snapshot, &first, &Registry::default(), &HashMap::new());
        let registry = registry_with_claims(claims);
        snapshot.target.started_at = now() + Duration::from_secs(1);
        let (new, current) = select(&snapshot, &first, &registry, &HashMap::new());
        assert!(new.is_empty());
        assert!(current.is_none());

        snapshot.peers.push(terminal(2));
        snapshot.candidates[0].modified_at = snapshot.target.started_at;
        let mut inputs = HashMap::from([(1, input(&first, vec![])), (2, input(&second, vec![]))]);
        let (new, current) = select(&snapshot, &first, &registry, &inputs);
        assert!(new.is_empty());
        assert!(current.is_none());

        inputs.insert(1, input(&first, vec![snapshot.target.started_at]));
        let (new, current) = select(&snapshot, &first, &registry, &inputs);
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].0, snapshot.candidates[0].rollout.path);
        assert!(new[0].1.is_process(&snapshot.target));
        assert_eq!(new[0].1.session, first);
        assert_eq!(current.unwrap().id.unwrap(), FIRST_ID);
    }

    #[test]
    fn explicit_resume_takes_over_an_exited_owners_claim_from_another_tab() {
        let first = SessionId("first".into());
        let second = SessionId("second".into());
        let mut snapshot = RolloutSnapshot {
            target: terminal(1),
            peers: vec![],
            candidates: vec![candidate(FIRST_ID, now())],
            direct_count: 0,
        };
        let (claims, _) = select(&snapshot, &first, &Registry::default(), &HashMap::new());
        let registry = registry_with_claims(claims);
        snapshot.target = terminal(2);
        snapshot.target.started_at = now() + Duration::from_secs(1);
        snapshot.target.command_id = Some(FIRST_ID.parse().unwrap());
        let (new, current) = select(&snapshot, &second, &registry, &HashMap::new());
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].0, snapshot.candidates[0].rollout.path);
        assert!(new[0].1.is_process(&snapshot.target));
        assert_eq!(new[0].1.session, second);
        assert_eq!(current.unwrap().id.unwrap(), FIRST_ID);
    }

    #[test]
    fn a_running_owner_blocks_explicit_resume_from_another_tab() {
        let first = SessionId("first".into());
        let second = SessionId("second".into());
        let mut snapshot = RolloutSnapshot {
            target: terminal(1),
            peers: vec![],
            candidates: vec![candidate(FIRST_ID, now())],
            direct_count: 0,
        };
        let (claims, _) = select(&snapshot, &first, &Registry::default(), &HashMap::new());
        let registry = registry_with_claims(claims);
        snapshot.peers.push(terminal(2));
        switch_target(&mut snapshot);
        snapshot.target.command_id = Some(FIRST_ID.parse().unwrap());
        let (new, current) = select(&snapshot, &second, &registry, &HashMap::new());
        assert!(new.is_empty());
        assert!(current.is_none());
    }

    #[test]
    fn explicit_resume_matches_across_folders_but_still_requires_tui_metadata_and_sessions_dir() {
        let session = SessionId("first".into());
        let mut target = terminal(1);
        target.command_id = Some(FIRST_ID.parse().unwrap());
        target.folder = Some("/changed".into());
        let mut snapshot = RolloutSnapshot {
            target,
            peers: vec![],
            candidates: vec![candidate(FIRST_ID, now())],
            direct_count: 0,
        };
        let (claims, current) = select(&snapshot, &session, &Registry::default(), &HashMap::new());
        assert_eq!(claims.len(), 1);
        assert_eq!(current.unwrap().id.unwrap(), FIRST_ID);

        snapshot.candidates[0].codex_tui = false;
        let (claims, current) = select(&snapshot, &session, &Registry::default(), &HashMap::new());
        assert!(claims.is_empty());
        assert!(current.is_none());

        snapshot.candidates[0].codex_tui = true;
        snapshot.target.sessions_dir = Some("/other/sessions".into());
        let (claims, current) = select(&snapshot, &session, &Registry::default(), &HashMap::new());
        assert!(claims.is_empty());
        assert!(current.is_none());
    }

    #[test]
    fn a_peer_naming_the_same_resume_id_blocks_a_claim_across_folders() {
        let session = SessionId("first".into());
        let mut target = terminal(1);
        let mut peer = terminal(2);
        target.command_id = Some(FIRST_ID.parse().unwrap());
        peer.command_id = target.command_id;
        peer.folder = Some("/changed".into());
        let snapshot = RolloutSnapshot {
            target,
            peers: vec![peer],
            candidates: vec![candidate(FIRST_ID, now())],
            direct_count: 0,
        };
        let (claims, current) = select(&snapshot, &session, &Registry::default(), &HashMap::new());
        assert!(claims.is_empty());
        assert!(current.is_none());
    }

    #[test]
    fn distinct_explicit_resume_ids_own_held_files_older_than_both_processes() {
        let first = SessionId("first".into());
        let second = SessionId("second".into());
        let mut target = terminal(1);
        target.command_id = Some(FIRST_ID.parse().unwrap());
        let mut peer = terminal(2);
        peer.command_id = Some(SECOND_ID.parse().unwrap());
        let before_start = target.started_at - Duration::from_micros(1);
        let mut snapshot = RolloutSnapshot {
            target,
            peers: vec![peer],
            candidates: vec![
                candidate(FIRST_ID, before_start),
                candidate(SECOND_ID, before_start),
            ],
            direct_count: 0,
        };
        let inputs = HashMap::from([
            (1, input(&first, vec![])),
            (2, input(&second, vec![before_start])),
        ]);
        let (claims, current) = select(&snapshot, &first, &Registry::default(), &inputs);
        assert_eq!(claims.len(), 1);
        assert_eq!(current.unwrap().id.unwrap(), FIRST_ID);
        switch_target(&mut snapshot);
        let (claims, current) = select(&snapshot, &second, &Registry::default(), &inputs);
        assert_eq!(claims.len(), 1);
        assert_eq!(current.unwrap().id.unwrap(), SECOND_ID);
    }

    #[test]
    fn a_peers_explicit_resume_id_has_priority_over_input() {
        let first = SessionId("first".into());
        let second = SessionId("second".into());
        let mut peer = terminal(1);
        peer.started_at = now() + Duration::from_micros(1);
        peer.command_id = Some(FIRST_ID.parse().unwrap());
        let snapshot = RolloutSnapshot {
            target: terminal(2),
            peers: vec![peer],
            candidates: vec![candidate(FIRST_ID, now()), candidate(SECOND_ID, now())],
            direct_count: 0,
        };
        let inputs = HashMap::from([(1, input(&first, vec![])), (2, input(&second, vec![now()]))]);
        let (claims, current) = select(&snapshot, &second, &Registry::default(), &inputs);
        assert_eq!(claims.len(), 1);
        assert_eq!(current.unwrap().id.unwrap(), SECOND_ID);
    }

    #[test]
    fn a_direct_file_can_only_be_claimed_by_its_holding_terminal_even_if_daemon_also_holds_it() {
        let first = SessionId("first".into());
        let second = SessionId("second".into());
        let mut direct = candidate(FIRST_ID, now());
        direct.terminal_holders.push(1);
        let path = direct.rollout.path.clone();
        let shared = candidate(SECOND_ID, now() - Duration::from_secs(1));
        let mut snapshot = RolloutSnapshot {
            target: terminal(2),
            peers: vec![terminal(1)],
            candidates: vec![direct, shared],
            direct_count: 0,
        };
        let inputs = HashMap::from([
            (1, input(&first, vec![])),
            (2, input(&second, vec![now() - Duration::from_secs(1)])),
        ]);
        let (claims, current) = select(&snapshot, &second, &Registry::default(), &inputs);
        assert_eq!(claims.len(), 1);
        assert_eq!(current.unwrap().id.unwrap(), SECOND_ID);

        switch_target(&mut snapshot);
        snapshot.direct_count = 1;
        let (claims, current) = select(&snapshot, &first, &Registry::default(), &inputs);
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].0, path);
        assert_eq!(claims[0].1.session, first);
        assert_eq!(current.unwrap().id.unwrap(), FIRST_ID);

        snapshot.direct_count = 0;
        snapshot.candidates[0].terminal_holders.clear();
        switch_target(&mut snapshot);
        let (_, current) = select(&snapshot, &second, &registry_with_claims(claims), &inputs);
        assert_eq!(current.unwrap().id.unwrap(), SECOND_ID);
    }

    #[test]
    fn a_direct_holder_displays_the_file_without_replacing_a_running_owners_claim() {
        let first = SessionId("first".into());
        let second = SessionId("second".into());
        let mut snapshot = RolloutSnapshot {
            target: terminal(1),
            peers: vec![],
            candidates: vec![candidate(FIRST_ID, now())],
            direct_count: 0,
        };
        let (claims, _) = select(&snapshot, &first, &Registry::default(), &HashMap::new());
        assert_eq!(claims.len(), 1);
        let registry = registry_with_claims(claims);

        snapshot.peers.push(terminal(2));
        switch_target(&mut snapshot);
        snapshot.candidates[0].terminal_holders.push(2);
        snapshot.direct_count = 1;
        let (new, current) = select(&snapshot, &second, &registry, &HashMap::new());
        assert_eq!(current.unwrap().path, snapshot.candidates[0].rollout.path);
        assert!(new.is_empty());
    }

    #[test]
    fn a_direct_holder_takes_over_an_exited_owners_claim_after_pid_reuse() {
        let first = SessionId("first".into());
        let second = SessionId("second".into());
        let mut snapshot = RolloutSnapshot {
            target: terminal(1),
            peers: vec![],
            candidates: vec![candidate(FIRST_ID, now())],
            direct_count: 0,
        };
        let (claims, _) = select(&snapshot, &first, &Registry::default(), &HashMap::new());
        assert_eq!(claims.len(), 1);
        let registry = registry_with_claims(claims);

        snapshot.target.started_at = now();
        snapshot.candidates[0].terminal_holders.push(1);
        snapshot.direct_count = 1;
        let (new, current) = select(&snapshot, &second, &registry, &HashMap::new());
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].0, snapshot.candidates[0].rollout.path);
        assert!(new[0].1.is_process(&snapshot.target));
        assert_eq!(new[0].1.session, second);
        assert_eq!(current.unwrap().path, snapshot.candidates[0].rollout.path);
    }

    #[test]
    fn an_unclaimed_worktree_file_remains_ambiguous_across_matching_folders() {
        let first = SessionId("first".into());
        let mut shared = candidate(FIRST_ID, now());
        let mut peer = terminal(2);
        peer.folder = Some("/worktree".into());
        shared.matching_folders.push("/worktree".into());
        let mut snapshot = RolloutSnapshot {
            target: terminal(1),
            peers: vec![peer],
            candidates: vec![shared],
            direct_count: 0,
        };
        assert!(
            select(&snapshot, &first, &Registry::default(), &HashMap::new())
                .1
                .is_none()
        );
        switch_target(&mut snapshot);
        assert!(
            select(&snapshot, &first, &Registry::default(), &HashMap::new())
                .1
                .is_none()
        );
    }

    #[test]
    fn input_retains_the_inclusive_window_and_expired_evidence_after_a_clock_step() {
        let session = SessionId("input".into());
        let mut history = input(&session, vec![]);
        let base = now();
        let second = Duration::from_secs(1);
        history.record(base);
        history.record(base + second * 2);
        history.record(base + second);
        assert_eq!(history.received_at(base + INPUT_WINDOW), Some(true));
        assert_eq!(history.received_at(base - second), Some(false));

        history.expire(base + INPUT_WINDOW + second);
        assert_eq!(history.received_at(base), None);
        assert_eq!(
            history.received_at(base + INPUT_WINDOW + second),
            Some(true)
        );
        history.expire(base + INPUT_WINDOW + second * 3);
        assert_eq!(history.received_at(base + INPUT_WINDOW + second * 2), None);
        assert_eq!(
            history.received_at(base + INPUT_WINDOW + second * 3),
            Some(false)
        );
    }

    #[test]
    fn input_attribution_requires_exactly_one_session_in_the_window_and_all_peers_in_host() {
        let first = SessionId("first".into());
        let second = SessionId("second".into());
        let snapshot = RolloutSnapshot {
            target: terminal(1),
            peers: vec![terminal(2)],
            candidates: vec![candidate(FIRST_ID, now())],
            direct_count: 0,
        };
        let input_time = now() - INPUT_WINDOW;
        let current = |other: Option<TerminalInput>| {
            let mut inputs = HashMap::from([(1, input(&first, vec![input_time]))]);
            inputs.extend(other.map(|other| (2, other)));
            select(&snapshot, &first, &Registry::default(), &inputs).1
        };
        assert!(current(Some(input(&second, vec![]))).is_some());
        assert!(
            current(Some(input(
                &second,
                vec![input_time - Duration::from_micros(1)]
            )))
            .is_some()
        );
        assert!(current(Some(input(&second, vec![now() + Duration::from_micros(1)]))).is_some());
        assert!(current(Some(input(&second, vec![now()]))).is_none());
        assert!(current(None).is_none());
        let mut expired = input(&second, vec![]);
        expired.expired_through = Some(now());
        assert!(current(Some(expired)).is_none());
    }
}
