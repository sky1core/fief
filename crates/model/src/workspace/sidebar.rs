use super::{Workspace, tabs::Tab};
use crate::labels::{Badge, shown_badge_status, sidebar_location, status_badge};
use fief_core::protocol::{ProgramState, SessionId, SessionInfo};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
};

pub const DEFAULT_SIDEBAR_WIDTH: f32 = 240.0;
pub const MIN_SIDEBAR_WIDTH: f32 = 216.0;
pub const MAX_SIDEBAR_WIDTH: f32 = 420.0;

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum SidebarGroupKey<'a> {
    #[serde(rename = "Worktree")]
    LegacyWorktree(Cow<'a, Path>),
    Repository(Cow<'a, Path>),
    #[serde(rename = "Folder")]
    LegacyFolder(Cow<'a, Path>),
    #[serde(rename = "Unknown")]
    LegacyUnknown,
    Folders,
}

impl<'a> SidebarGroupKey<'a> {
    fn for_session(info: &'a SessionInfo) -> Self {
        match sidebar_location(info) {
            (Some(_), Some(git)) => Self::Repository(Cow::Borrowed(&git.repository)),
            _ => Self::Folders,
        }
    }

    pub fn to_owned_key(&self) -> SidebarGroupKey<'static> {
        match self {
            Self::LegacyWorktree(path) => {
                SidebarGroupKey::LegacyWorktree(Cow::Owned(path.to_path_buf()))
            }
            Self::Repository(path) => SidebarGroupKey::Repository(Cow::Owned(path.to_path_buf())),
            Self::LegacyFolder(path) => {
                SidebarGroupKey::LegacyFolder(Cow::Owned(path.to_path_buf()))
            }
            Self::LegacyUnknown => SidebarGroupKey::LegacyUnknown,
            Self::Folders => SidebarGroupKey::Folders,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::LegacyWorktree(path) | Self::Repository(path) | Self::LegacyFolder(path) => {
                Some(path)
            }
            Self::LegacyUnknown | Self::Folders => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Sidebar {
    order: Vec<SessionId>,
    collapsed: HashSet<SidebarGroupKey<'static>>,
}

impl Sidebar {
    pub(super) fn replace_session(&mut self, previous: &SessionId, replacement: SessionId) {
        if let Some(id) = self.order.iter_mut().find(|id| *id == previous) {
            *id = replacement;
        }
    }

    pub(super) fn reconcile(
        &mut self,
        sessions: &BTreeMap<SessionId, SessionInfo>,
        replacements: &mut HashMap<SessionId, SessionId>,
        failed_sessions: &HashSet<SessionId>,
    ) {
        self.order.retain_mut(|id| {
            if let Some(replacement) = replacements.remove(id) {
                *id = replacement;
                true
            } else {
                sessions.contains_key(id) || failed_sessions.contains(id)
            }
        });
    }

    fn order_after_move<'a>(
        &self,
        sessions: &BTreeMap<SessionId, SessionInfo>,
        visible_order: impl Iterator<Item = &'a SessionId>,
    ) -> Vec<SessionId> {
        let mut hidden_after: HashMap<Option<&SessionId>, Vec<&SessionId>> = HashMap::new();
        let mut previous_visible = None;
        let mut hidden_count = 0;
        for id in &self.order {
            if sessions.contains_key(id) {
                previous_visible = Some(id);
            } else {
                hidden_after.entry(previous_visible).or_default().push(id);
                hidden_count += 1;
            }
        }

        let mut order = Vec::with_capacity(sessions.len() + hidden_count);
        if let Some(leading) = hidden_after.remove(&None) {
            order.extend(leading.into_iter().cloned());
        }
        for id in visible_order {
            order.push(id.clone());
            if let Some(hidden) = hidden_after.remove(&Some(id)) {
                order.extend(hidden.into_iter().cloned());
            }
        }
        order
    }
}

pub struct SidebarEntry<'a> {
    pub info: &'a SessionInfo,
    pub tab: Option<&'a Tab>,
}

pub struct SidebarGroup<'a> {
    pub key: SidebarGroupKey<'a>,
    pub entries: Vec<SidebarEntry<'a>>,
    pub collapsed: bool,
}

impl SidebarGroup<'_> {
    pub fn display_label(&self) -> &str {
        match sidebar_location(self.entries[0].info) {
            (Some(_), Some(git)) => &git.repo,
            _ => "Folders",
        }
    }

    pub fn display_path(&self) -> Option<&Path> {
        let SidebarGroupKey::Repository(git_dir) = &self.key else {
            return self.key.path();
        };
        if git_dir.file_name() == Some(".git".as_ref()) {
            return git_dir.parent();
        }
        let main_worktree = self
            .entries
            .iter()
            .filter_map(|entry| sidebar_location(entry.info).1)
            .find(|git| git.worktree.is_none());
        Some(main_worktree.map_or(git_dir.as_ref(), |git| git.root.as_path()))
    }

    pub fn summary_badge(&self) -> Option<Badge> {
        self.entries
            .iter()
            .filter_map(|entry| shown_badge_status(entry.info))
            .min_by_key(|status| match status.state {
                ProgramState::Blocked => 0,
                ProgramState::Error => 1,
                ProgramState::Attention => 2,
                ProgramState::Done => 3,
                ProgramState::Working => 4,
                ProgramState::Idle => 5,
            })
            .map(status_badge)
    }
}

pub enum SidebarItem<'a> {
    Session(&'a SessionId),
    Group(&'a SidebarGroupKey<'a>),
}

#[derive(Clone, Copy)]
pub enum SidebarDropSide {
    Before,
    After,
}

impl Workspace {
    pub fn sidebar_groups<'a>(
        &'a self,
        sessions: &'a BTreeMap<SessionId, SessionInfo>,
    ) -> Vec<SidebarGroup<'a>> {
        let mut remaining: HashMap<_, _> = sessions
            .values()
            .map(|info| (&info.id, SidebarEntry { info, tab: None }))
            .collect();
        let panes = self.panes();
        let tabs = || panes.iter().flat_map(|pane| pane.tabs());
        for tab in tabs() {
            if let Some(entry) = remaining.get_mut(&tab.session) {
                entry.tab = Some(tab);
            }
        }
        let collapsed: &HashSet<SidebarGroupKey<'a>> = &self.sidebar.collapsed;
        let mut groups: Vec<SidebarGroup<'a>> = Vec::new();
        let mut positions = HashMap::new();
        let order = self
            .sidebar
            .order
            .iter()
            .chain(tabs().map(|tab| &tab.session))
            .chain(sessions.keys());
        for id in order {
            let Some(entry) = remaining.remove(id) else {
                continue;
            };
            let key = SidebarGroupKey::for_session(entry.info);
            let index = *positions.entry(key.clone()).or_insert_with(|| {
                let index = groups.len();
                groups.push(SidebarGroup {
                    collapsed: collapsed.contains(&key),
                    key,
                    entries: Vec::new(),
                });
                index
            });
            groups[index].entries.push(entry);
        }
        groups
    }

    pub fn toggle_sidebar_group(&mut self, key: &SidebarGroupKey<'static>) {
        if !self.sidebar.collapsed.remove(key) {
            self.sidebar.collapsed.insert(key.clone());
        }
    }

    pub fn remove_sidebar_session(&mut self, session: &SessionId) -> bool {
        if let Some(index) = self.sidebar.order.iter().position(|id| id == session) {
            self.sidebar.order.remove(index);
            return true;
        }
        false
    }

    pub fn move_sidebar_item(
        &mut self,
        sessions: &BTreeMap<SessionId, SessionInfo>,
        source: SidebarItem<'_>,
        target: SidebarItem<'_>,
        side: SidebarDropSide,
    ) -> bool {
        let mut groups = self.sidebar_groups(sessions);
        let moved = match (source, target) {
            (SidebarItem::Group(source), SidebarItem::Group(target)) => {
                let from = groups.iter().position(|group| &group.key == source);
                let to = groups.iter().position(|group| &group.key == target);
                move_relative(&mut groups, from, to, side)
            }
            (SidebarItem::Session(source), SidebarItem::Session(target)) => {
                groups.iter_mut().any(|group| {
                    let from = group
                        .entries
                        .iter()
                        .position(|entry| &entry.info.id == source);
                    let to = group
                        .entries
                        .iter()
                        .position(|entry| &entry.info.id == target);
                    move_relative(&mut group.entries, from, to, side)
                })
            }
            _ => false,
        };
        if !moved {
            return false;
        }
        let visible_order = groups
            .into_iter()
            .flat_map(|group| group.entries.into_iter().map(|entry| &entry.info.id));
        self.sidebar.order = self.sidebar.order_after_move(sessions, visible_order);
        true
    }
}

fn move_relative<T>(
    entries: &mut Vec<T>,
    from: Option<usize>,
    to: Option<usize>,
    side: SidebarDropSide,
) -> bool {
    let (Some(from), Some(to)) = (from, to) else {
        return false;
    };
    if from == to {
        return false;
    }
    let destination =
        to + usize::from(matches!(side, SidebarDropSide::After)) - usize::from(from < to);
    if destination == from {
        return false;
    }
    let entry = entries.remove(from);
    entries.insert(destination, entry);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{persistence::decode, restore::Restore, tabs::TabState};
    use fief_core::protocol::{
        AgentPlace, AgentProgram, ExitInfo, GitHead, GitInfo, ProgramStatus,
    };

    fn session(id: &str, cwd: Option<&str>, root: Option<&str>) -> SessionInfo {
        SessionInfo {
            id: SessionId(id.into()),
            cwd: cwd.map(Into::into),
            git: root.map(|root| GitInfo {
                root: root.into(),
                repository: Path::new(root).join(".git"),
                repo: "project".into(),
                worktree: None,
                head: GitHead::Branch("main".into()),
            }),
            agent: None,
            agent_place: None,
            agent_program: None,
            agent_session_id: None,
            pid: 0,
            created_unix_ms: 0,
            title: None,
            process: None,
            shell: "zsh".into(),
            status: None,
            working: false,
            exit: None,
            resume: None,
        }
    }

    fn workspace(tabs: &[&str]) -> Workspace {
        let mut workspace = Workspace::new("/start".into());
        workspace.close_tab(
            workspace.focused().unwrap(),
            workspace.focused_tab().unwrap().id(),
        );
        for id in tabs {
            workspace.add_tab(
                workspace.focused(),
                SessionId((*id).into()),
                Some(Restore::shell_in("/start".into())),
                TabState::Live,
            );
        }
        workspace
    }

    fn session_map<const N: usize>(infos: [SessionInfo; N]) -> BTreeMap<SessionId, SessionInfo> {
        infos
            .into_iter()
            .map(|info| (info.id.clone(), info))
            .collect()
    }

    fn rows<'a>(
        workspace: &'a Workspace,
        sessions: &'a BTreeMap<SessionId, SessionInfo>,
    ) -> Vec<Vec<&'a str>> {
        workspace
            .sidebar_groups(sessions)
            .into_iter()
            .map(|group| {
                group
                    .entries
                    .iter()
                    .map(|entry| entry.info.id.0.as_str())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn agent_sessions_group_by_the_recorded_folder_when_available() {
        let workspace = workspace(&["agent", "shell", "recorded"]);
        let shell = session("shell", Some("/shell/src"), Some("/shell"));
        let recorded = session("recorded", Some("/recorded/src"), Some("/recorded"));
        let mut agent = shell.clone();
        agent.id = SessionId("agent".into());
        agent.agent_program = Some(AgentProgram::Codex);
        agent.agent_place = Some(AgentPlace {
            cwd: "/recorded/src".into(),
            git: recorded.git.clone(),
            edited_git: shell.git.clone(),
        });
        let grouped = |agent: SessionInfo| {
            let sessions = session_map([agent, shell.clone(), recorded.clone()]);
            rows(&workspace, &sessions)
                .into_iter()
                .map(|group| group.into_iter().map(str::to_owned).collect::<Vec<_>>())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            grouped(agent.clone()),
            [vec!["agent", "recorded"], vec!["shell"]]
        );
        agent.agent_place.as_mut().unwrap().git = None;
        assert_eq!(
            grouped(agent.clone()),
            [vec!["agent"], vec!["shell"], vec!["recorded"]]
        );
        agent.agent_place = None;
        assert_eq!(grouped(agent), [vec!["agent", "shell"], vec!["recorded"]]);
    }

    #[test]
    fn sessions_share_a_repository_or_the_folders_group() {
        let workspace = workspace(&["repo", "folder", "unknown", "linked", "nested"]);
        let mut linked = session("linked", Some("/linked/nested"), Some("/linked"));
        linked.git.as_mut().unwrap().repository = "/repo/.git".into();
        let sessions = session_map([
            session("repo", Some("/repo"), Some("/repo")),
            session("nested", Some("/repo/nested"), Some("/repo")),
            linked,
            session("folder", Some("/folder"), None),
            session("other-folder", Some("/other"), None),
            session("unknown", None, None),
            session("also-unknown", None, None),
        ]);
        let groups = workspace.sidebar_groups(&sessions);
        assert_eq!(
            rows(&workspace, &sessions),
            [
                vec!["repo", "linked", "nested"],
                vec!["folder", "unknown", "also-unknown", "other-folder"],
            ]
        );
        assert_eq!(
            groups
                .iter()
                .map(SidebarGroup::display_path)
                .collect::<Vec<_>>(),
            [Some(Path::new("/repo")), None]
        );
        assert_eq!(
            groups
                .iter()
                .map(SidebarGroup::display_label)
                .collect::<Vec<_>>(),
            ["project", "Folders"]
        );
        assert_eq!(
            groups
                .into_iter()
                .map(|group| group.key)
                .collect::<Vec<_>>(),
            [
                SidebarGroupKey::Repository(Cow::Borrowed(Path::new("/repo/.git"))),
                SidebarGroupKey::Folders,
            ]
        );
    }

    #[test]
    fn repository_headers_show_the_main_worktree_or_the_bare_repository() {
        let workspace = workspace(&["linked-sub", "sub", "bare"]);
        let mut sub = session("sub", Some("/main/sub"), Some("/main/sub"));
        sub.git.as_mut().unwrap().repository = "/main/.git/modules/sub".into();
        let mut linked_sub = session("linked-sub", Some("/sub-linked"), Some("/sub-linked"));
        linked_sub.git = Some(GitInfo {
            worktree: Some("sub-linked".into()),
            ..sub.git.clone().unwrap()
        });
        let mut bare = session("bare", Some("/linked"), Some("/linked"));
        bare.git = Some(GitInfo {
            repository: "/project.git".into(),
            worktree: Some("linked".into()),
            ..bare.git.unwrap()
        });
        let sessions = session_map([linked_sub, sub, bare]);
        assert_eq!(
            workspace
                .sidebar_groups(&sessions)
                .iter()
                .map(SidebarGroup::display_path)
                .collect::<Vec<_>>(),
            [
                Some(Path::new("/main/sub")),
                Some(Path::new("/project.git"))
            ]
        );
    }

    #[test]
    fn loads_layouts_with_old_worktree_collapse_keys() {
        let workspace = workspace(&["repo"]);
        let mut layout = serde_json::to_value(&workspace).unwrap();
        layout["sidebar"]["collapsed"] = serde_json::json!([{"Worktree": "/repo"}]);
        let restored = decode(&serde_json::to_vec(&layout).unwrap()).unwrap();
        let sessions = session_map([session("repo", Some("/repo"), Some("/repo"))]);
        assert!(!restored.sidebar_groups(&sessions)[0].collapsed);
    }

    #[test]
    fn loads_layouts_with_old_folder_collapse_keys_without_collapsing_folders() {
        let workspace = workspace(&["folder", "unknown", "repo"]);
        let mut layout = serde_json::to_value(&workspace).unwrap();
        layout["sidebar"]["collapsed"] =
            serde_json::json!([{"Folder": "/folder"}, "Unknown", {"Repository": "/repo/.git"}]);
        let restored = decode(&serde_json::to_vec(&layout).unwrap()).unwrap();
        let sessions = session_map([
            session("folder", Some("/folder"), None),
            session("unknown", None, None),
            session("repo", Some("/repo"), Some("/repo")),
        ]);
        assert_eq!(
            rows(&restored, &sessions),
            [vec!["folder", "unknown"], vec!["repo"]]
        );
        let groups = restored.sidebar_groups(&sessions);
        assert!(!groups[0].collapsed);
        assert!(groups[1].collapsed);
    }

    #[test]
    fn moves_use_the_visible_order_and_new_sessions_follow_the_saved_entries() {
        let mut workspace = workspace(&["a", "c", "b"]);
        let mut sessions = session_map([
            session("a", Some("/one"), Some("/one")),
            session("b", Some("/one"), Some("/one")),
            session("c", Some("/two"), Some("/two")),
            session("orphan", Some("/three"), Some("/three")),
        ]);
        let a = SessionId("a".into());
        let b = SessionId("b".into());
        let c = SessionId("c".into());
        assert!(!workspace.move_sidebar_item(
            &sessions,
            SidebarItem::Session(&a),
            SidebarItem::Session(&c),
            SidebarDropSide::Before,
        ));
        assert_eq!(
            rows(&workspace, &sessions),
            [vec!["a", "b"], vec!["c"], vec!["orphan"]]
        );
        assert!(workspace.move_sidebar_item(
            &sessions,
            SidebarItem::Session(&b),
            SidebarItem::Session(&a),
            SidebarDropSide::Before,
        ));
        let one = SidebarGroupKey::Repository(Cow::Borrowed(Path::new("/one/.git")));
        let two = SidebarGroupKey::Repository(Cow::Borrowed(Path::new("/two/.git")));
        workspace.toggle_sidebar_group(&one.to_owned_key());
        assert!(workspace.move_sidebar_item(
            &sessions,
            SidebarItem::Group(&two),
            SidebarItem::Group(&one),
            SidebarDropSide::Before,
        ));
        assert_eq!(
            rows(&workspace, &sessions),
            [vec!["c"], vec!["b", "a"], vec!["orphan"]]
        );

        for (id, with_tab) in [
            ("z-new-tab", true),
            ("a-unassigned", false),
            ("y-new-tab", true),
        ] {
            let info = session(id, Some("/one"), Some("/one"));
            if with_tab {
                workspace.add_tab(workspace.focused(), info.id.clone(), None, TabState::Live);
            }
            sessions.insert(info.id.clone(), info);
        }
        assert_eq!(
            rows(&workspace, &sessions),
            [
                vec!["c"],
                vec!["b", "a", "z-new-tab", "y-new-tab", "a-unassigned"],
                vec!["orphan"],
            ]
        );

        assert!(workspace.remove_sidebar_session(&b));
        assert!(!workspace.remove_sidebar_session(&b));
        sessions.remove(&b);
        assert_eq!(
            rows(&workspace, &sessions)[1],
            ["a", "z-new-tab", "y-new-tab", "a-unassigned"]
        );
    }

    #[test]
    fn collapsed_summary_uses_badge_visibility_and_sidebar_priority() {
        let mut sessions = session_map([
            session("working", None, None),
            session("done", None, None),
            session("attention", None, None),
            session("error", None, None),
            session("blocked", None, None),
            session("exited", None, None),
            session("idle", None, None),
        ]);
        for (id, state) in [
            ("working", ProgramState::Working),
            ("done", ProgramState::Done),
            ("attention", ProgramState::Attention),
            ("error", ProgramState::Error),
            ("blocked", ProgramState::Blocked),
            ("exited", ProgramState::Blocked),
            ("idle", ProgramState::Idle),
        ] {
            sessions.get_mut(&SessionId(id.into())).unwrap().status = Some(ProgramStatus {
                state,
                kind: None,
                app: None,
                title: None,
                message: None,
                progress: None,
                seen: false,
            });
        }
        sessions.get_mut(&SessionId("exited".into())).unwrap().exit = Some(ExitInfo::Code(1));
        let mut workspace = workspace(&[]);
        workspace.toggle_sidebar_group(&SidebarGroupKey::Folders);
        for (id, state) in [
            ("blocked", ProgramState::Blocked),
            ("error", ProgramState::Error),
            ("attention", ProgramState::Attention),
            ("done", ProgramState::Done),
            ("working", ProgramState::Working),
        ] {
            let group = workspace.sidebar_groups(&sessions).pop().unwrap();
            assert!(group.collapsed);
            assert_eq!(group.summary_badge().unwrap().color_state, Some(state));
            let id = SessionId(id.into());
            if matches!(state, ProgramState::Done | ProgramState::Error) {
                sessions.get_mut(&id).unwrap().status.as_mut().unwrap().seen = true;
            } else {
                sessions.remove(&id);
            }
        }
        assert!(
            workspace.sidebar_groups(&sessions)[0]
                .summary_badge()
                .is_none()
        );
    }

    #[test]
    fn sidebar_move_preserves_the_first_position_of_a_failed_tab() {
        let mut workspace = workspace(&["a", "b", "c"]);
        let mut sessions = session_map([
            session("a", Some("/folder"), None),
            session("b", Some("/folder"), None),
            session("c", Some("/folder"), None),
        ]);
        let a = SessionId("a".into());
        let b = SessionId("b".into());
        let c = SessionId("c".into());
        assert!(workspace.move_sidebar_item(
            &sessions,
            SidebarItem::Session(&b),
            SidebarItem::Session(&a),
            SidebarDropSide::Before,
        ));
        let (pane, tab) = workspace.find_session(&b).unwrap();
        assert!(workspace.activate_tab(pane, tab));
        sessions.remove(&b);
        let restored = SessionId("restored-b".into());
        workspace.reconcile_sessions(&sessions, || restored.clone());
        workspace.begin_waiting_tabs(pane, |session, _| assert_eq!(session, &restored));
        assert_eq!(
            workspace.complete_tab_creation(&restored, Err("Restore failed".into())),
            Some(pane)
        );
        assert_eq!(rows(&workspace, &sessions), [vec!["a", "c"]]);
        assert!(workspace.move_sidebar_item(
            &sessions,
            SidebarItem::Session(&c),
            SidebarItem::Session(&a),
            SidebarDropSide::Before,
        ));

        assert!(workspace.restart_failed_tab(pane, tab, || "/folder".into()));
        let restarted = &workspace.focused_tab().unwrap().session;
        assert_ne!(restarted, &restored);
        sessions.insert(
            restarted.clone(),
            session(&restarted.0, Some("/folder"), None),
        );
        assert_eq!(
            rows(&workspace, &sessions),
            [vec![restarted.0.as_str(), "c", "a"]]
        );
    }

    #[test]
    fn missing_sidebar_sessions_follow_their_preceding_visible_session_in_order() {
        let mut workspace = workspace(&["a", "b", "c", "d", "e"]);
        let mut sessions = session_map([
            session("a", None, None),
            session("b", None, None),
            session("c", None, None),
            session("d", None, None),
            session("e", None, None),
        ]);
        let a = SessionId("a".into());
        let b = SessionId("b".into());
        let c = SessionId("c".into());
        let d = SessionId("d".into());
        assert!(workspace.move_sidebar_item(
            &sessions,
            SidebarItem::Session(&c),
            SidebarItem::Session(&b),
            SidebarDropSide::Before,
        ));
        let b = sessions.remove(&b).unwrap();
        let c = sessions.remove(&c).unwrap();
        assert!(workspace.move_sidebar_item(
            &sessions,
            SidebarItem::Session(&a),
            SidebarItem::Session(&d),
            SidebarDropSide::After,
        ));
        assert_eq!(rows(&workspace, &sessions), [vec!["d", "a", "e"]]);

        sessions.insert(b.id.clone(), b);
        sessions.insert(c.id.clone(), c);
        assert_eq!(rows(&workspace, &sessions), [vec!["d", "a", "c", "b", "e"]]);
    }

    #[test]
    fn reconciling_a_tab_without_restore_data_keeps_its_sidebar_position_on_restart() {
        let mut workspace = workspace(&["a"]);
        let mut sessions = session_map([session("a", None, None), session("b", None, None)]);
        let a = SessionId("a".into());
        let b = SessionId("b".into());
        workspace.add_tab(workspace.focused(), b.clone(), None, TabState::Live);
        assert!(workspace.move_sidebar_item(
            &sessions,
            SidebarItem::Session(&b),
            SidebarItem::Session(&a),
            SidebarDropSide::Before,
        ));
        let (pane, tab) = workspace.find_session(&b).unwrap();
        sessions.remove(&b);
        workspace.reconcile_sessions(&sessions, || panic!("no tab has a restore to allocate"));
        let failed = workspace.focused_tab().unwrap();
        assert_eq!(failed.session, b);
        assert!(matches!(failed.state, TabState::Failed(_)));
        assert_eq!(rows(&workspace, &sessions), [vec!["a"]]);

        assert!(workspace.restart_failed_tab(pane, tab, || "/folder".into()));
        let restarted = &workspace.focused_tab().unwrap().session;
        assert_ne!(restarted, &b);
        sessions.insert(restarted.clone(), session(&restarted.0, None, None));
        assert_eq!(
            rows(&workspace, &sessions),
            [vec![restarted.0.as_str(), "a"]]
        );
    }

    #[test]
    fn dropping_a_session_in_place_does_not_save_an_order() {
        let mut workspace = workspace(&["a", "b"]);
        let before = workspace.clone();
        let sessions = session_map([session("a", None, None), session("b", None, None)]);
        let a = SessionId("a".into());
        let b = SessionId("b".into());
        assert!(!workspace.move_sidebar_item(
            &sessions,
            SidebarItem::Session(&a),
            SidebarItem::Session(&b),
            SidebarDropSide::Before,
        ));
        assert!(!workspace.move_sidebar_item(
            &sessions,
            SidebarItem::Session(&b),
            SidebarItem::Session(&a),
            SidebarDropSide::After,
        ));
        assert_eq!(workspace, before);
    }

    #[test]
    fn saved_sidebar_restores_order_after_tabs_receive_new_session_ids() {
        let mut workspace = workspace(&["a", "b"]);
        let sessions = session_map([
            session("a", Some("/folder"), None),
            session("b", Some("/folder"), None),
            session("orphan", Some("/repo"), Some("/repo")),
        ]);
        let a = SessionId("a".into());
        let b = SessionId("b".into());
        assert!(workspace.move_sidebar_item(
            &sessions,
            SidebarItem::Session(&b),
            SidebarItem::Session(&a),
            SidebarDropSide::Before,
        ));
        workspace.toggle_sidebar_group(&SidebarGroupKey::Folders);
        let saved = serde_json::to_vec(&workspace).unwrap();
        let mut restored = decode(&saved).unwrap();
        assert_eq!(rows(&restored, &sessions), [vec!["b", "a"], vec!["orphan"]]);
        assert!(restored.sidebar_groups(&sessions)[0].collapsed);

        let mut ids = ["new-a", "new-b"].into_iter();
        restored.reconcile_sessions(&BTreeMap::new(), || SessionId(ids.next().unwrap().into()));
        let replacement_sessions = session_map([
            session("new-a", Some("/folder"), None),
            session("new-b", Some("/folder"), None),
            session("new-orphan", Some("/folder"), None),
        ]);
        assert_eq!(
            rows(&restored, &replacement_sessions),
            [vec!["new-b", "new-a", "new-orphan"]]
        );
        assert!(!restored.remove_sidebar_session(&SessionId("orphan".into())));
        assert!(restored.sidebar_groups(&replacement_sessions)[0].collapsed);

        let mut old_file: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        old_file.as_object_mut().unwrap().remove("sidebar").unwrap();
        let old = decode(&serde_json::to_vec(&old_file).unwrap()).unwrap();
        assert_eq!(rows(&old, &sessions), [vec!["a", "b"], vec!["orphan"]]);
        assert!(!old.sidebar_groups(&sessions)[0].collapsed);
    }
}
