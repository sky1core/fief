use super::{
    Workspace,
    restore::Restore,
    split::{Direction, Node},
};
use crate::notify::{Alert, alert};
use fief_core::protocol::{SessionId, SessionInfo};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

pub fn has_alert_cleared_on_view(info: &SessionInfo) -> bool {
    matches!(
        alert(info),
        Some(Alert::Done | Alert::Error | Alert::Attention)
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PaneId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TabId(pub u64);

#[derive(Clone, Debug, Default, PartialEq)]
pub enum TabState {
    Waiting,
    Creating,
    #[default]
    Live,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tab {
    id: TabId,
    pub session: SessionId,
    pub restore: Option<Restore>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(skip)]
    pub state: TabState,
}

impl Tab {
    pub(super) fn new(
        id: TabId,
        session: SessionId,
        restore: Option<Restore>,
        state: TabState,
    ) -> Self {
        Self {
            id,
            session,
            restore,
            name: None,
            state,
        }
    }

    pub fn id(&self) -> TabId {
        self.id
    }

    pub(super) fn waiting_shell(&self) -> Option<(&SessionId, &Restore)> {
        (self.state == TabState::Waiting).then(|| {
            (
                &self.session,
                self.restore
                    .as_ref()
                    .expect("waiting tab has a restore record"),
            )
        })
    }

    fn start_shell(&mut self, cwd: PathBuf) -> SessionId {
        self.restore = Some(Restore::shell_in(cwd));
        self.state = TabState::Waiting;
        std::mem::replace(&mut self.session, new_session_id())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pane {
    id: PaneId,
    tabs: Vec<Tab>,
    active: TabId,
}

impl Pane {
    pub(super) fn with_tab(id: PaneId, tab: Tab) -> Self {
        Self {
            id,
            active: tab.id,
            tabs: vec![tab],
        }
    }

    pub fn id(&self) -> PaneId {
        self.id
    }

    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    pub fn active_id(&self) -> TabId {
        self.active
    }

    fn insert_tab(&mut self, index: usize, tab: Tab) {
        self.active = tab.id;
        self.tabs.insert(index, tab);
    }

    fn remove_tab(&mut self, index: usize) -> Option<Tab> {
        if self.tabs.len() == 1 {
            return None;
        }
        let tab = self.tabs.remove(index);
        if self.active == tab.id {
            self.active = self.tabs[index.min(self.tabs.len() - 1)].id;
        }
        Some(tab)
    }

    fn into_only_tab(self) -> Tab {
        let [tab]: [Tab; 1] = self
            .tabs
            .try_into()
            .expect("removed pane has exactly one tab");
        tab
    }

    pub(super) fn validate_tabs(&self) -> Result<(), String> {
        if self.tabs.is_empty() {
            return Err("pane has no tabs".into());
        }
        if !self.tabs.iter().any(|tab| tab.id == self.active) {
            return Err("active tab does not exist in its pane".into());
        }
        Ok(())
    }

    pub fn active_index(&self) -> usize {
        self.tabs
            .iter()
            .position(|tab| tab.id == self.active)
            .expect("active tab exists")
    }

    pub fn active_tab(&self) -> &Tab {
        &self.tabs[self.active_index()]
    }

    fn activate(&mut self, id: TabId) -> bool {
        if self.tabs.iter().any(|tab| tab.id == id) {
            self.active = id;
            true
        } else {
            false
        }
    }

    fn step_tab(&mut self, forward: bool) {
        let index = self.active_index();
        let len = self.tabs.len();
        self.active = self.tabs[if forward {
            (index + 1) % len
        } else {
            (index + len - 1) % len
        }]
        .id;
    }

    fn select_tab(&mut self, index: TabIndex) -> bool {
        let tab = match index {
            TabIndex::At(index) => self.tabs.get(index),
            TabIndex::Last => self.tabs.last(),
        };
        if let Some(tab) = tab {
            self.active = tab.id;
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TabIndex {
    At(usize),
    Last,
}

#[derive(Clone, Copy)]
pub enum TabDestination {
    InPane(PaneId, TabIndex),
    Beside(PaneId, Direction),
}

pub fn new_session_id() -> SessionId {
    SessionId(uuid::Uuid::new_v4().to_string())
}

impl Workspace {
    pub(super) fn allocate_tab(
        &mut self,
        session: SessionId,
        restore: Option<Restore>,
        state: TabState,
    ) -> Tab {
        let id = TabId(self.next_tab);
        self.next_tab += 1;
        Tab::new(id, session, restore, state)
    }
    pub fn begin_waiting_tabs(
        &mut self,
        pane: PaneId,
        mut create: impl FnMut(&SessionId, &Restore),
    ) {
        let pane = self.pane_mut(pane).expect("view has a pane");
        for tab in &mut pane.tabs {
            if let Some((session, restore)) = tab.waiting_shell() {
                create(session, restore);
                tab.state = TabState::Creating;
            }
        }
    }

    pub fn complete_tab_creation(
        &mut self,
        session: &SessionId,
        result: Result<(), String>,
    ) -> Option<PaneId> {
        let (pane, id) = self.find_session(session)?;
        let tab = self.tab_mut(pane, id)?;
        if tab.state != TabState::Creating {
            return None;
        }
        tab.state = match result {
            Ok(()) => TabState::Live,
            Err(message) => TabState::Failed(message),
        };
        (self.pane(pane).expect("pane exists").active_id() == id).then_some(pane)
    }

    pub fn restart_failed_tab(
        &mut self,
        pane: PaneId,
        tab: TabId,
        cwd: impl FnOnce() -> PathBuf,
    ) -> bool {
        if let Some(tab) = self.tab_mut(pane, tab)
            && matches!(tab.state, TabState::Failed(_))
        {
            let previous = tab.start_shell(cwd());
            let replacement = tab.session.clone();
            self.sidebar.replace_session(&previous, replacement);
            return true;
        }
        false
    }

    pub(super) fn for_each_tab_mut(&mut self, mut visit: impl FnMut(&mut Tab)) {
        let mut visit_pane = |pane: &mut Pane| {
            pane.tabs.iter_mut().for_each(&mut visit);
        };
        if let Some(root) = &mut self.root {
            root.for_each_pane_mut(&mut visit_pane);
        }
        if let Some(floating) = &mut self.floating {
            visit_pane(floating.pane_mut());
        }
    }

    pub fn activate_tab(&mut self, pane: PaneId, tab: TabId) -> bool {
        self.pane_mut(pane).is_some_and(|pane| pane.activate(tab))
    }

    pub fn step_focused_tab(&mut self, forward: bool) -> Option<PaneId> {
        let id = self.focused?;
        self.pane_mut(id)
            .expect("focused pane exists")
            .step_tab(forward);
        Some(id)
    }

    pub fn select_focused_tab(&mut self, index: TabIndex) -> Option<PaneId> {
        let id = self.focused?;
        self.pane_mut(id)
            .expect("focused pane exists")
            .select_tab(index)
            .then_some(id)
    }

    fn tab_mut(&mut self, pane: PaneId, tab: TabId) -> Option<&mut Tab> {
        self.pane_mut(pane)?
            .tabs
            .iter_mut()
            .find(|entry| entry.id == tab)
    }

    pub(super) fn set_tab_restore(&mut self, pane: PaneId, tab: TabId, restore: Restore) -> bool {
        if let Some(tab) = self.tab_mut(pane, tab)
            && tab.restore.as_ref() != Some(&restore)
        {
            tab.restore = Some(restore);
            return true;
        }
        false
    }

    pub fn focused_tab(&self) -> Option<&Tab> {
        self.pane(self.focused?).map(Pane::active_tab)
    }

    pub fn tabs(&self) -> impl Iterator<Item = (PaneId, &Tab)> {
        self.panes()
            .into_iter()
            .flat_map(|pane| pane.tabs.iter().map(move |tab| (pane.id, tab)))
    }

    pub fn find_session(&self, session: &SessionId) -> Option<(PaneId, TabId)> {
        self.tabs()
            .find(|(_, tab)| &tab.session == session)
            .map(|(id, tab)| (id, tab.id))
    }

    pub fn tab_location(&self, tab: TabId) -> Option<(PaneId, usize)> {
        self.panes().into_iter().find_map(|pane| {
            pane.tabs
                .iter()
                .position(|entry| entry.id == tab)
                .map(|index| (pane.id, index))
        })
    }

    pub fn rename_tab(&mut self, tab: TabId, name: &str) -> bool {
        let Some((pane, _)) = self.tab_location(tab) else {
            return false;
        };
        let tab = self.tab_mut(pane, tab).expect("located tab exists");
        let name = name.trim();
        let name = (!name.is_empty()).then_some(name);
        if tab.name.as_deref() == name {
            return false;
        }
        tab.name = name.map(str::to_owned);
        true
    }

    pub fn sessions_without_tabs<'a>(
        &self,
        sessions: &'a BTreeMap<SessionId, SessionInfo>,
    ) -> Vec<&'a SessionInfo> {
        let mut unassigned: Vec<_> = sessions
            .values()
            .filter(|info| self.find_session(&info.id).is_none())
            .collect();
        unassigned.sort_by_key(|info| info.created_unix_ms);
        unassigned
    }

    pub fn next_waiting_session<'a>(
        &self,
        sessions: &'a BTreeMap<SessionId, SessionInfo>,
    ) -> Option<&'a SessionId> {
        let mut order: Vec<_> = self.tabs().map(|(_, tab)| &tab.session).collect();
        order.extend(
            self.sessions_without_tabs(sessions)
                .into_iter()
                .map(|info| &info.id),
        );
        if let Some(current) = self.focused_tab() {
            let index = order
                .iter()
                .position(|session| *session == &current.session)
                .expect("focused tab is in the layout");
            order.rotate_left(index + 1);
            order.pop();
        }
        order
            .into_iter()
            .filter_map(|session| sessions.get(session))
            .find(|info| alert(info).is_some())
            .map(|info| &info.id)
    }
    pub fn add_tab(
        &mut self,
        target: Option<PaneId>,
        session: SessionId,
        restore: Option<Restore>,
        state: TabState,
    ) -> PaneId {
        let tab = self.allocate_tab(session, restore, state);
        let id = match target {
            Some(id) => {
                let pane = self.pane_mut(id).expect("target pane exists");
                pane.insert_tab(pane.tabs.len(), tab);
                id
            }
            None => {
                assert!(self.root.is_none());
                let id = self.allocate_pane();
                self.root = Some(Node::Pane(Pane::with_tab(id, tab)));
                id
            }
        };
        self.focus_pane(id);
        id
    }
    pub fn close_tab(&mut self, target: PaneId, tab: TabId) -> bool {
        let Some(pane) = self.pane(target) else {
            return false;
        };
        let Some(index) = pane.tabs.iter().position(|entry| entry.id == tab) else {
            return false;
        };
        self.take_tab(target, index);
        true
    }

    fn take_tab(&mut self, source: PaneId, index: usize) -> Tab {
        let pane = self.pane_mut(source).expect("source pane exists");
        if let Some(tab) = pane.remove_tab(index) {
            return tab;
        }
        self.close_pane(source)
            .expect("source pane exists")
            .into_only_tab()
    }

    fn move_insertion_index(
        &self,
        source: (PaneId, usize),
        target: PaneId,
        index: TabIndex,
    ) -> Option<usize> {
        let count = self.pane(target)?.tabs.len();
        let index = match index {
            TabIndex::At(index) if index <= count => index,
            TabIndex::At(_) => return None,
            TabIndex::Last => count,
        };
        if source.0 == target {
            let index = index - usize::from(source.1 < index);
            (source.1 != index).then_some(index)
        } else {
            Some(index)
        }
    }

    fn can_split_with_tab(&self, source: PaneId, target: PaneId) -> bool {
        let Some(pane) = self.root.as_ref().and_then(|root| root.find(target)) else {
            return false;
        };
        source != target || pane.tabs.len() > 1
    }

    pub fn can_move_tab(&self, tab: TabId, destination: TabDestination) -> bool {
        let Some(source) = self.tab_location(tab) else {
            return false;
        };
        match destination {
            TabDestination::InPane(target, index) => {
                self.move_insertion_index(source, target, index).is_some()
            }
            TabDestination::Beside(target, _) => self.can_split_with_tab(source.0, target),
        }
    }

    pub fn move_tab(
        &mut self,
        tab: TabId,
        destination: TabDestination,
    ) -> Option<(PaneId, PaneId)> {
        let source = self.tab_location(tab)?;
        let target = match destination {
            TabDestination::InPane(target, index) => {
                let index = self.move_insertion_index(source, target, index)?;
                let tab = self.take_tab(source.0, source.1);
                let pane = self.pane_mut(target).expect("destination pane exists");
                pane.insert_tab(index, tab);
                target
            }
            TabDestination::Beside(target, side) => {
                if !self.can_split_with_tab(source.0, target) {
                    return None;
                }
                let tab = self.take_tab(source.0, source.1);
                self.split_with(target, side, tab)
            }
        };
        self.focus_pane(target);
        Some((source.0, target))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        drop_target::TabBarDrop, persistence, split::Axis, tests::session_with_status,
    };
    use super::*;
    use crate::geometry::size;
    use fief_core::protocol::ProgramState;

    #[test]
    fn reordering_a_tab_uses_the_index_before_removal() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let pane = workspace.focused().unwrap();
        let a = workspace.focused_tab().unwrap().id();
        let b = add_live_tab(&mut workspace, pane, "b");
        let c = add_live_tab(&mut workspace, pane, "c");

        let before_b = TabDestination::InPane(pane, TabIndex::At(1));
        let before_c = TabDestination::InPane(pane, TabIndex::At(2));
        let end = TabDestination::InPane(pane, TabIndex::Last);
        assert!(!workspace.can_move_tab(a, before_b));
        assert_eq!(workspace.move_tab(a, before_b), None);
        assert_eq!(workspace.focused_tab().unwrap().id(), c);
        assert_eq!(workspace.move_tab(a, before_c), Some((pane, pane)));
        assert_eq!(tab_ids(&workspace, pane), [b, a, c]);
        assert_eq!(workspace.focused_tab().unwrap().id(), a);
        assert_eq!(workspace.move_tab(b, end), Some((pane, pane)));
        assert_eq!(tab_ids(&workspace, pane), [a, c, b]);
        assert_eq!(workspace.move_tab(b, end), None);
        assert!(workspace.validate().is_ok());
    }

    #[test]
    fn renaming_trims_a_tab_name_and_clears_it_when_blank() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let pane = workspace.focused().unwrap();
        let tab = workspace.focused_tab().unwrap().id();
        let session = workspace.focused_tab().unwrap().session.clone();
        let other_pane = workspace
            .split(pane, Axis::Horizontal, "/tmp/b".into())
            .unwrap();

        assert!(!workspace.rename_tab(tab, "\t\u{3000}"));
        assert!(workspace.rename_tab(tab, "\t  코드 검토 \u{3000}"));
        assert!(!workspace.rename_tab(tab, "코드 검토"));
        let named = workspace.pane(pane).unwrap().active_tab();
        assert_eq!(named.name.as_deref(), Some("코드 검토"));
        assert_eq!(named.session, session);
        assert_eq!(workspace.focused(), Some(other_pane));
        assert_eq!(workspace.focused_tab().unwrap().name, None);

        assert!(workspace.rename_tab(tab, " \t"));
        assert_eq!(workspace.pane(pane).unwrap().active_tab().name, None);

        assert!(workspace.close_tab(pane, tab));
        assert!(!workspace.rename_tab(tab, "Closed tab"));
    }

    #[test]
    fn moving_tabs_between_panes_activates_the_moved_tab_and_collapses_the_empty_branch() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let left = workspace.focused().unwrap();
        let a = workspace.focused_tab().unwrap().id();
        let b = add_live_tab(&mut workspace, left, "b");
        let right = workspace
            .split(left, Axis::Horizontal, "/tmp/c".into())
            .unwrap();
        let c = workspace.focused_tab().unwrap().id();
        let bottom = workspace
            .split(right, Axis::Vertical, "/tmp/d".into())
            .unwrap();
        workspace.move_divider_to(&[true], 250.0, 1000.0);

        assert_eq!(
            workspace.move_tab(b, TabDestination::InPane(right, TabIndex::At(0))),
            Some((left, right))
        );
        assert_eq!(workspace.pane(left).unwrap().active_id(), a);
        assert_eq!(tab_ids(&workspace, right), [b, c]);
        assert_eq!(workspace.focused_tab().unwrap().id(), b);
        assert_eq!(
            workspace.find_session(&SessionId("b".into())),
            Some((right, b))
        );

        assert_eq!(
            workspace.move_tab(a, TabDestination::InPane(right, TabIndex::Last)),
            Some((left, right))
        );
        assert!(workspace.pane(left).is_none());
        assert_eq!(tab_ids(&workspace, right), [b, c, a]);
        assert_eq!(workspace.focused_tab().unwrap().id(), a);
        assert!(matches!(
            workspace.root(),
            Some(Node::Split(split)) if split.axis() == Axis::Vertical && split.ratio() == 0.25
        ));
        assert_eq!(
            workspace.neighbor(right, Direction::Down, &[]),
            Some(bottom)
        );
        assert!(workspace.validate().is_ok());
    }

    #[test]
    fn splitting_on_each_side_moves_the_existing_tab_and_preserves_its_session() {
        for (side, axis, before) in [
            (Direction::Left, Axis::Horizontal, true),
            (Direction::Right, Axis::Horizontal, false),
            (Direction::Up, Axis::Vertical, true),
            (Direction::Down, Axis::Vertical, false),
        ] {
            let mut workspace = Workspace::new("/tmp/a".into());
            let pane = workspace.focused().unwrap();
            let first = workspace.focused_tab().unwrap().id();
            let beside = TabDestination::Beside(pane, side);
            assert_eq!(workspace.move_tab(first, beside), None);
            let moved = add_live_tab(&mut workspace, pane, "moved");

            let (source, new) = workspace.move_tab(moved, beside).unwrap();
            assert_eq!(source, pane);
            assert_eq!(workspace.focused(), Some(new));
            assert_eq!(workspace.focused_tab().unwrap().id(), moved);
            assert_eq!(
                workspace.find_session(&SessionId("moved".into())),
                Some((new, moved))
            );
            assert_eq!(tab_ids(&workspace, pane), [first]);
            let Some(Node::Split(split)) = workspace.root() else {
                panic!("expected a split");
            };
            assert_eq!((split.axis(), split.ratio()), (axis, 0.5));
            let (expected_first, expected_second) = if before { (new, pane) } else { (pane, new) };
            assert!(matches!(split.first(), Node::Pane(pane) if pane.id == expected_first));
            assert!(matches!(split.second(), Node::Pane(pane) if pane.id == expected_second));
            assert!(workspace.validate().is_ok());
        }
    }

    #[test]
    fn splitting_another_pane_with_the_only_source_tab_removes_the_source() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let left = workspace.focused().unwrap();
        let moved = workspace.focused_tab().unwrap().id();
        let right = workspace
            .split(left, Axis::Horizontal, "/tmp/b".into())
            .unwrap();
        let (_, top) = workspace
            .move_tab(moved, TabDestination::Beside(right, Direction::Up))
            .unwrap();

        assert!(workspace.pane(left).is_none());
        assert_eq!(tab_ids(&workspace, top), [moved]);
        assert_eq!(workspace.neighbor(top, Direction::Down, &[]), Some(right));
        assert!(workspace.validate().is_ok());
    }

    #[test]
    fn dropping_the_last_split_tab_before_a_floating_tab_preserves_it_in_saved_layout() {
        let mut workspace = Workspace::new("/tmp/split".into());
        let split = workspace.focused().unwrap();
        let moved = workspace.focused_tab().unwrap().clone();
        workspace.toggle_zoom(split);
        workspace.toggle_floating(|| "/tmp/float".into(), size(1000., 800.));
        let floating = workspace.focused().unwrap();
        let existing = workspace.focused_tab().unwrap().id();
        let before = TabBarDrop::Before(existing)
            .destination(&workspace)
            .unwrap();

        assert!(workspace.can_move_tab(moved.id(), before));
        assert_eq!(
            workspace.move_tab(moved.id(), before),
            Some((split, floating))
        );
        assert!(workspace.root().is_none());
        assert_eq!(workspace.zoomed(), None);
        assert_eq!(workspace.focused(), Some(floating));
        assert_eq!(workspace.focused_tab(), Some(&moved));

        let saved = persistence::decode(&serde_json::to_vec(&workspace).unwrap()).unwrap();
        assert!(saved.root().is_none());
        assert_eq!(saved.focused(), Some(floating));
        assert_eq!(tab_ids(&saved, floating), [moved.id(), existing]);
        assert_eq!(saved.focused_tab().unwrap().session, moved.session);
    }

    #[test]
    fn dropping_floating_tabs_into_the_split_layout_unmaximizes_then_removes_the_floating_pane() {
        let mut workspace = Workspace::new("/tmp/split".into());
        let split = workspace.focused().unwrap();
        let existing = workspace.focused_tab().unwrap().id();
        workspace.toggle_floating(|| "/tmp/float".into(), size(1000., 800.));
        let floating = workspace.focused().unwrap();
        let last = workspace.focused_tab().unwrap().clone();
        let moved = add_live_tab(&mut workspace, floating, "moved");
        workspace.toggle_zoom(floating);
        assert!(workspace.floating().unwrap().is_maximized());

        let edge = TabDestination::Beside(split, Direction::Up);
        assert!(workspace.can_move_tab(moved, edge));
        let (source, top) = workspace.move_tab(moved, edge).unwrap();
        assert_eq!(source, floating);
        assert_eq!(workspace.neighbor(top, Direction::Down, &[]), Some(split));
        assert_eq!(workspace.focused(), Some(top));
        assert_eq!(
            workspace.find_session(&SessionId("moved".into())),
            Some((top, moved))
        );
        let floating_pane = workspace.floating().unwrap();
        assert!(floating_pane.is_visible());
        assert!(!floating_pane.is_maximized());
        assert_eq!(floating_pane.pane().active_tab(), &last);

        let end = TabDestination::InPane(split, TabIndex::Last);
        assert!(workspace.can_move_tab(last.id(), end));
        assert_eq!(workspace.move_tab(last.id(), end), Some((floating, split)));
        assert!(workspace.floating().is_none());
        assert_eq!(tab_ids(&workspace, split), [existing, last.id()]);
        assert_eq!(workspace.focused(), Some(split));
        assert_eq!(workspace.focused_tab(), Some(&last));
        assert!(workspace.validate().is_ok());
    }

    #[test]
    fn waiting_sessions_follow_layout_and_then_creation_order_before_wrapping() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let left = workspace.focused().unwrap();
        add_live_tab(&mut workspace, left, "before");
        let current = add_live_tab(&mut workspace, left, "current");
        let right = workspace
            .split(left, Axis::Horizontal, "/tmp/c".into())
            .unwrap();
        add_live_tab(&mut workspace, right, "seen");
        add_live_tab(&mut workspace, right, "after");
        workspace.focus_pane(left);
        assert_eq!(workspace.focused_tab().unwrap().id(), current);
        let mut sessions = BTreeMap::from([
            session_with_status("before", 1, ProgramState::Error, false),
            session_with_status("current", 2, ProgramState::Blocked, false),
            session_with_status("seen", 3, ProgramState::Done, true),
            session_with_status("after", 4, ProgramState::Blocked, true),
            session_with_status("z-older", 5, ProgramState::Attention, false),
            session_with_status("a-newer", 6, ProgramState::Error, false),
        ]);

        for expected in ["after", "z-older", "a-newer", "before"] {
            let expected = SessionId(expected.into());
            assert_eq!(workspace.next_waiting_session(&sessions), Some(&expected));
            sessions.get_mut(&expected).unwrap().status = None;
        }
        assert_eq!(workspace.next_waiting_session(&sessions), None);
    }

    #[test]
    fn viewing_clears_unseen_results_and_attention() {
        use ProgramState::*;
        for (state, seen, expected) in [
            (Idle, false, false),
            (Working, false, false),
            (Blocked, false, false),
            (Done, false, true),
            (Done, true, false),
            (Error, false, true),
            (Error, true, false),
            (Attention, false, true),
        ] {
            let (_, mut info) = session_with_status("session", 1, state, seen);
            assert_eq!(
                has_alert_cleared_on_view(&info),
                expected,
                "{state:?}, seen={seen}"
            );
            info.status = None;
            assert!(!has_alert_cleared_on_view(&info));
        }
    }

    #[test]
    fn a_focused_waiting_tab_is_never_the_target() {
        let workspace = Workspace::new("/tmp/a".into());
        let current = &workspace.focused_tab().unwrap().session;
        let sessions = BTreeMap::from([session_with_status(
            &current.0,
            1,
            ProgramState::Blocked,
            false,
        )]);

        assert_eq!(workspace.next_waiting_session(&sessions), None);
    }

    #[test]
    fn without_tabs_the_first_waiting_session_in_creation_order_is_the_target() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let pane = workspace.focused().unwrap();
        let tab = workspace.focused_tab().unwrap().id();
        assert!(workspace.close_tab(pane, tab));
        let sessions = BTreeMap::from([
            session_with_status("seen", 1, ProgramState::Error, true),
            session_with_status("z-older", 2, ProgramState::Blocked, false),
            session_with_status("a-newer", 3, ProgramState::Done, false),
        ]);

        assert_eq!(
            workspace.next_waiting_session(&sessions),
            Some(&SessionId("z-older".into()))
        );
    }

    fn add_live_tab(workspace: &mut Workspace, pane: PaneId, session: &str) -> TabId {
        workspace.add_tab(Some(pane), SessionId(session.into()), None, TabState::Live);
        workspace.focused_tab().unwrap().id()
    }

    fn tab_ids(workspace: &Workspace, pane: PaneId) -> Vec<TabId> {
        workspace
            .pane(pane)
            .unwrap()
            .tabs()
            .iter()
            .map(|tab| tab.id())
            .collect()
    }

    #[test]
    fn tab_operations_follow_order_and_keep_focus_in_the_pane() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let id = workspace.focused().unwrap();
        let first = workspace.focused_tab().unwrap().id();
        workspace.add_tab(Some(id), SessionId("s2".into()), None, TabState::Live);
        let second = workspace.focused_tab().unwrap().id();
        workspace.add_tab(Some(id), SessionId("s3".into()), None, TabState::Live);
        let third = workspace.focused_tab().unwrap().id();
        let pane = workspace.pane_mut(id).unwrap();
        assert_eq!(
            pane.tabs().iter().map(|tab| tab.id()).collect::<Vec<_>>(),
            [first, second, third]
        );

        pane.step_tab(true);
        assert_eq!(pane.active_id(), first);
        pane.step_tab(false);
        assert_eq!(pane.active_id(), third);
        assert!(pane.select_tab(TabIndex::At(1)));
        assert_eq!(pane.active_id(), second);
        assert!(!pane.select_tab(TabIndex::At(7)));
        assert_eq!(pane.active_id(), second);
        assert!(pane.select_tab(TabIndex::Last));
        assert_eq!(pane.active_id(), third);
        assert!(pane.activate(first));
        assert_eq!(pane.active_id(), first);

        assert_eq!(
            workspace.find_session(&SessionId("s2".into())),
            Some((id, second))
        );
        workspace.add_tab(Some(id), SessionId("s4".into()), None, TabState::Live);
        let fourth = workspace.focused_tab().unwrap().id();
        assert!(workspace.pane_mut(id).unwrap().activate(first));
        assert!(workspace.close_tab(id, fourth));
        assert_eq!(workspace.focused_tab().unwrap().id(), first);
        assert!(workspace.close_tab(id, first));
        assert_eq!(workspace.focused_tab().unwrap().id(), second);
        assert!(workspace.pane_mut(id).unwrap().activate(third));
        assert!(workspace.close_tab(id, third));
        assert_eq!(workspace.focused_tab().unwrap().id(), second);
        assert!(workspace.close_tab(id, second));
        assert!(workspace.root.is_none());
        assert!(workspace.focused().is_none());
        assert!(workspace.validate().is_ok());
    }
}
