use super::{Workspace, tabs::PaneId};

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct ZoomedPane(Option<PaneId>);

impl Workspace {
    pub fn focused(&self) -> Option<PaneId> {
        self.focused
    }

    pub(super) fn focus_pane(&mut self, id: PaneId) -> bool {
        if let Some(floating) = &mut self.floating {
            floating.update_focus(id);
        }
        self.focused.replace(id) != Some(id)
    }

    pub(super) fn split_pane_closed(&mut self, target: PaneId, next: Option<PaneId>) {
        if self.zoomed.0 == Some(target) {
            self.zoomed.0 = None;
        }
        if self.focused == Some(target) {
            let visible_floating = self
                .floating
                .as_ref()
                .filter(|floating| floating.is_visible())
                .map(|floating| floating.pane().id());
            self.focused = next.or(visible_floating);
        }
        if let Some(floating) = &mut self.floating {
            floating.split_pane_closed(target, next);
        }
    }

    pub fn zoomed(&self) -> Option<PaneId> {
        self.zoomed.0
    }

    pub fn zoom_needs_focus(&self, id: PaneId) -> bool {
        self.focused != Some(id) && self.zoomed.0 != Some(id) && self.pane(id).is_some()
    }

    pub fn toggle_zoom(&mut self, id: PaneId) {
        if self.zoomed.0 == Some(id) {
            self.zoomed.0 = None;
        } else if self.pane(id).is_some() {
            if self.focused != Some(id) {
                self.focus_pane(id);
            }
            if let Some(floating) = self.floating.as_mut().filter(|pane| pane.pane().id() == id) {
                floating.toggle_maximized();
            } else {
                self.zoomed.0 = Some(id);
            }
        }
    }

    pub fn focus_step(&mut self, forward: bool) -> Option<PaneId> {
        let focused = self.focused?;
        let mut order: Vec<PaneId> = match self.zoomed.0 {
            Some(zoomed) => vec![zoomed],
            None => self.split_panes().iter().map(|pane| pane.id()).collect(),
        };
        order.extend(
            self.floating
                .as_ref()
                .filter(|floating| floating.is_visible())
                .map(|floating| floating.pane().id()),
        );
        let current = order.iter().position(|id| *id == focused)?;
        let next = if forward {
            (current + 1) % order.len()
        } else {
            (current + order.len() - 1) % order.len()
        };
        let id = order[next];
        self.focus_pane(id);
        Some(id)
    }
}

#[derive(Default)]
pub struct PaneFocus {
    history: Vec<PaneId>,
}

impl PaneFocus {
    pub fn record(&mut self, workspace: &mut Workspace, id: PaneId) -> bool {
        if !workspace.is_floating(id) {
            if workspace.zoomed.0.is_some_and(|zoomed| zoomed != id) {
                workspace.zoomed.0 = None;
            }
            if self.history.first() != Some(&id) {
                self.history.retain(|pane| *pane != id);
                self.history.insert(0, id);
            }
        }
        workspace.focus_pane(id)
    }

    pub fn remove(&mut self, id: PaneId) {
        self.history.retain(|pane| *pane != id);
    }

    pub fn history(&self) -> &[PaneId] {
        &self.history
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        persistence,
        split::Axis,
        split::Direction,
        tabs::{TabDestination, TabIndex},
    };
    use super::*;
    use crate::geometry::size;

    #[test]
    fn split_close_and_focus_keep_tree_consistent() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let first = workspace.focused().unwrap();
        let right = workspace
            .split(first, Axis::Horizontal, "/tmp/a".into())
            .unwrap();
        let below = workspace
            .split(right, Axis::Vertical, "/tmp/a".into())
            .unwrap();
        assert_eq!(workspace.panes().len(), 3);
        assert_eq!(workspace.focused(), Some(below));
        assert!(workspace.validate().is_ok());

        assert!(workspace.close_tab(below, workspace.pane(below).unwrap().active_id()));
        assert_eq!(workspace.focused(), Some(right));
        assert_eq!(
            workspace
                .panes()
                .iter()
                .map(|pane| pane.id())
                .collect::<Vec<_>>(),
            vec![first, right]
        );

        assert_eq!(workspace.focus_step(true), Some(first));
        assert_eq!(workspace.focused(), Some(first));
        workspace.close_tab(first, workspace.pane(first).unwrap().active_id());
        workspace.close_tab(right, workspace.pane(right).unwrap().active_id());
        assert!(workspace.root.is_none());
        assert_eq!(workspace.focused(), None);
        assert!(workspace.validate().is_ok());
    }

    #[test]
    fn split_zoom_requires_an_existing_pane_and_ends_when_it_closes() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let pane = workspace.focused().unwrap();
        let tab = workspace.focused_tab().unwrap().id();
        let missing = PaneId(u64::MAX);

        workspace.toggle_zoom(missing);
        assert_eq!(workspace.zoomed(), None);
        workspace.toggle_zoom(pane);
        workspace.toggle_zoom(missing);
        assert_eq!(workspace.zoomed(), Some(pane));

        let restored = persistence::decode(&serde_json::to_vec(&workspace).unwrap()).unwrap();
        assert_eq!(restored.zoomed(), None);

        assert!(workspace.close_tab(pane, tab));
        assert!(workspace.pane(pane).is_none());
        assert_eq!(workspace.zoomed(), None);
    }

    #[test]
    fn focus_steps_through_visible_panes_with_the_floating_pane_last() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let left = workspace.focused().unwrap();
        let right = workspace
            .split(left, Axis::Horizontal, "/tmp/a".into())
            .unwrap();
        let below = workspace
            .split(right, Axis::Vertical, "/tmp/a".into())
            .unwrap();
        let area = size(1000.0, 800.0);
        workspace.toggle_floating(|| "/tmp/float".into(), area);
        let floating = workspace.focused().unwrap();
        let mut focus = PaneFocus::default();
        let mut step = |workspace: &mut Workspace, forward| {
            let id = workspace.focus_step(forward).unwrap();
            focus.record(workspace, id);
            id
        };

        assert_eq!(step(&mut workspace, true), left);
        assert_eq!(step(&mut workspace, true), right);
        assert_eq!(step(&mut workspace, true), below);
        assert_eq!(step(&mut workspace, true), floating);
        assert_eq!(step(&mut workspace, false), below);
        assert_eq!(step(&mut workspace, true), floating);

        workspace.toggle_zoom(floating);
        assert!(workspace.floating().unwrap().is_maximized());
        assert_eq!(step(&mut workspace, true), left);
        assert!(!workspace.floating().unwrap().is_maximized());

        workspace.toggle_zoom(right);
        assert_eq!(workspace.zoomed(), Some(right));
        assert_eq!(step(&mut workspace, true), floating);
        assert_eq!(step(&mut workspace, true), right);
        assert_eq!(step(&mut workspace, false), floating);
        assert_eq!(workspace.zoomed(), Some(right));

        workspace.hide_floating();
        assert_eq!(workspace.focused(), Some(right));
        assert_eq!(step(&mut workspace, true), right);
        workspace.toggle_zoom(right);
        assert_eq!(step(&mut workspace, true), below);
        assert_eq!(step(&mut workspace, true), left);
    }

    #[test]
    fn moving_the_last_tab_clears_zoom_when_the_source_pane_is_removed() {
        let mut workspace = Workspace::new("/tmp/left".into());
        let left = workspace.focused().unwrap();
        let tab = workspace.focused_tab().unwrap().id();
        let right = workspace
            .split(left, Axis::Horizontal, "/tmp/right".into())
            .unwrap();
        workspace.toggle_zoom(left);
        workspace.toggle_floating(|| "/tmp/float".into(), size(1000.0, 800.0));
        let floating = workspace.focused().unwrap();

        assert_eq!(
            workspace.move_tab(tab, TabDestination::Beside(floating, Direction::Left)),
            None
        );
        assert_eq!(workspace.zoomed(), Some(left));
        assert_eq!(
            workspace.move_tab(tab, TabDestination::InPane(right, TabIndex::Last)),
            Some((left, right))
        );
        assert!(workspace.pane(left).is_none());
        assert_eq!(workspace.zoomed(), None);
    }
}
