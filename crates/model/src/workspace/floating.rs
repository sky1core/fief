use super::{
    Workspace,
    restore::Restore,
    tabs::{Pane, PaneId, TabState, new_session_id},
};
use crate::geometry::{
    Point, Rect, ResizeEdge, Size, pixel_clamp, pixel_max, pixel_min, point, size,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FloatingPane {
    pane: Pane,
    visible: bool,
    frame: FloatingFrame,
    split_focus: Option<PaneId>,
    #[serde(skip)]
    maximized: bool,
}

impl FloatingPane {
    pub fn pane(&self) -> &Pane {
        &self.pane
    }

    pub(super) fn pane_mut(&mut self) -> &mut Pane {
        &mut self.pane
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn frame(&self) -> FloatingFrame {
        self.frame
    }

    pub(super) fn split_focus(&self) -> Option<PaneId> {
        self.split_focus
    }

    pub(super) fn update_focus(&mut self, id: PaneId) {
        if id == self.pane.id() {
            self.visible = true;
        } else {
            self.maximized = false;
            self.split_focus = Some(id);
        }
    }

    pub(super) fn split_pane_closed(&mut self, target: PaneId, next: Option<PaneId>) {
        if self.split_focus == Some(target) {
            self.split_focus = next;
        }
    }

    pub(super) fn toggle_maximized(&mut self) {
        self.maximized = !self.maximized;
    }

    pub fn is_maximized(&self) -> bool {
        self.maximized
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FloatingFrame {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

#[derive(Clone, Copy)]
enum FrameEdge {
    Start,
    End,
}

impl FloatingFrame {
    const MIN_WIDTH: f32 = 360.0;
    const MIN_HEIGHT: f32 = 200.0;
    const MARGIN: f32 = 16.0;

    fn lower_right(area: Size) -> Self {
        let mut frame = Self {
            x: 0.0,
            y: 0.0,
            width: 0.60,
            height: 0.55,
        };
        let bounds = frame.bounds(area);
        frame.x = pixel_max(area.width - bounds.size.width - Self::MARGIN, 0.0)
            / pixel_max(area.width, 1.0);
        frame.y = pixel_max(area.height - bounds.size.height - Self::MARGIN, 0.0)
            / pixel_max(area.height, 1.0);
        frame
    }

    pub(super) fn is_valid(self) -> bool {
        [self.x, self.y, self.width, self.height]
            .into_iter()
            .all(|value| (0.0..=1.0).contains(&value))
    }

    pub fn bounds(self, area: Size) -> Rect {
        let width = pixel_clamp(
            area.width * self.width,
            pixel_min(Self::MIN_WIDTH, area.width),
            area.width,
        );
        let height = pixel_clamp(
            area.height * self.height,
            pixel_min(Self::MIN_HEIGHT, area.height),
            area.height,
        );
        Rect::new(
            point(
                pixel_min(area.width * self.x, area.width - width),
                pixel_min(area.height * self.y, area.height - height),
            ),
            size(width, height),
        )
    }

    pub fn dragged(self, area: Size, delta: Point, edge: Option<ResizeEdge>) -> Self {
        use FrameEdge::{End, Start};
        use ResizeEdge::*;

        let bounds = self.bounds(area);
        let left = bounds.left();
        let top = bounds.top();
        let x_edge = match edge {
            Some(Left | TopLeft | BottomLeft) => Some(Start),
            Some(Right | TopRight | BottomRight) => Some(End),
            _ => None,
        };
        let y_edge = match edge {
            Some(Top | TopLeft | TopRight) => Some(Start),
            Some(Bottom | BottomLeft | BottomRight) => Some(End),
            _ => None,
        };
        let (left, width) = if edge.is_none() {
            (
                pixel_clamp(left + delta.x, 0.0, area.width - bounds.size.width),
                bounds.size.width,
            )
        } else {
            Self::resize_span(
                left,
                bounds.size.width,
                delta.x,
                area.width,
                Self::MIN_WIDTH,
                x_edge,
            )
        };
        let (top, height) = if edge.is_none() {
            (
                pixel_clamp(top + delta.y, 0.0, area.height - bounds.size.height),
                bounds.size.height,
            )
        } else {
            Self::resize_span(
                top,
                bounds.size.height,
                delta.y,
                area.height,
                Self::MIN_HEIGHT,
                y_edge,
            )
        };

        let mut frame = self;
        if width != bounds.size.width {
            frame.width = width / area.width;
        }
        if height != bounds.size.height {
            frame.height = height / area.height;
        }
        if left != pixel_min(area.width * self.x, area.width - width) {
            frame.x = left / area.width;
        }
        if top != pixel_min(area.height * self.y, area.height - height) {
            frame.y = top / area.height;
        }
        frame
    }

    fn resize_span(
        start: f32,
        length: f32,
        delta: f32,
        limit: f32,
        minimum: f32,
        edge: Option<FrameEdge>,
    ) -> (f32, f32) {
        let minimum = pixel_min(minimum, limit);
        match edge {
            Some(FrameEdge::Start) => {
                let travel = pixel_clamp(delta, -start, length - minimum);
                (start + travel, length - travel)
            }
            Some(FrameEdge::End) => (
                start,
                pixel_clamp(length + delta, minimum, pixel_max(limit - start, minimum)),
            ),
            None => (start, length),
        }
    }
}

impl Workspace {
    pub(super) fn remove_floating(&mut self) -> Pane {
        self.hide_floating();
        self.floating.take().expect("floating pane exists").pane
    }

    pub fn floating(&self) -> Option<&FloatingPane> {
        self.floating.as_ref()
    }

    pub fn pane_visible(&self, id: PaneId) -> bool {
        self.floating
            .as_ref()
            .is_none_or(|floating| floating.pane.id() != id || floating.visible)
    }

    pub fn is_floating(&self, id: PaneId) -> bool {
        self.floating
            .as_ref()
            .is_some_and(|floating| floating.pane.id() == id)
    }

    pub fn toggle_floating(&mut self, start_folder: impl FnOnce() -> PathBuf, area: Size) {
        match &self.floating {
            Some(floating) if self.focused == Some(floating.pane.id()) => self.hide_floating(),
            Some(floating) => {
                self.focus_pane(floating.pane.id());
            }
            None => {
                let id = self.allocate_pane();
                let tab = self.allocate_tab(
                    new_session_id(),
                    Some(Restore::shell_in(start_folder())),
                    TabState::Waiting,
                );
                self.floating = Some(FloatingPane {
                    pane: Pane::with_tab(id, tab),
                    visible: true,
                    frame: FloatingFrame::lower_right(area),
                    split_focus: self.focused,
                    maximized: false,
                });
                self.focus_pane(id);
            }
        }
    }

    pub fn hide_floating(&mut self) {
        let floating = self.floating.as_mut().expect("floating pane exists");
        floating.visible = false;
        floating.maximized = false;
        if self.focused == Some(floating.pane.id()) {
            self.focused = floating.split_focus;
        }
    }

    pub fn update_floating_frame(&mut self, frame: FloatingFrame) -> bool {
        let floating = self.floating.as_mut().expect("drag has a floating pane");
        if floating.frame == frame {
            return false;
        }
        floating.frame = frame;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        persistence,
        split::{Axis, Direction},
        tabs::{TabDestination, TabIndex},
        tests::session_with_status,
    };
    use super::*;
    use fief_core::protocol::{ProgramState, SessionId};
    use std::{collections::BTreeMap, path::Path};

    #[test]
    fn floating_toggle_creates_hides_shows_and_refocuses() {
        let mut workspace = Workspace::new("/tmp/split".into());
        let split = workspace.focused().unwrap();
        let area = size(1000.0, 800.0);
        workspace.toggle_floating(|| "/tmp/start".into(), area);
        let floating = workspace.focused().unwrap();
        let tab = workspace.focused_tab().unwrap();
        assert_ne!(floating, split);
        assert_eq!(tab.restore.as_ref().unwrap().cwd, Path::new("/tmp/start"));
        assert_eq!(tab.state, TabState::Waiting);
        assert_eq!(
            workspace.floating.as_ref().unwrap().frame.bounds(area),
            Rect::new(point(384.0, 344.0), size(600.0, 440.0))
        );
        let session = tab.session.clone();

        workspace.toggle_zoom(floating);
        workspace.focus_pane(floating);
        assert!(workspace.floating.as_ref().unwrap().is_maximized());
        workspace.toggle_floating(|| panic!("existing pane"), area);
        assert_eq!(workspace.focused(), Some(split));
        assert!(!workspace.floating.as_ref().unwrap().visible);
        assert!(!workspace.floating.as_ref().unwrap().is_maximized());
        workspace.toggle_floating(|| panic!("existing pane"), area);
        assert_eq!(workspace.focused(), Some(floating));
        assert!(workspace.floating.as_ref().unwrap().visible);
        assert!(!workspace.floating.as_ref().unwrap().is_maximized());

        workspace.toggle_zoom(floating);
        workspace.focus_pane(split);
        assert!(workspace.floating.as_ref().unwrap().visible);
        assert!(!workspace.floating.as_ref().unwrap().is_maximized());
        workspace.toggle_floating(|| panic!("existing pane"), area);
        assert_eq!(workspace.focused(), Some(floating));
        assert!(workspace.floating.as_ref().unwrap().visible);
        assert_eq!(workspace.focused_tab().unwrap().session, session);
    }

    #[test]
    fn creating_a_split_pane_restores_the_floating_pane() {
        let mut workspace = Workspace::new("/tmp/split".into());
        let split = workspace.focused().unwrap();
        workspace.toggle_floating(|| "/tmp/float".into(), size(1000.0, 800.0));
        workspace.toggle_zoom(workspace.focused().unwrap());

        let added = workspace.split(split, Axis::Horizontal, "/tmp/new".into());

        assert!(added.is_some());
        assert_eq!(workspace.focused(), added);
        assert!(!workspace.floating.as_ref().unwrap().is_maximized());
    }

    #[test]
    fn opening_the_first_split_tab_restores_the_floating_pane() {
        let mut workspace = Workspace::new("/tmp/split".into());
        let split = workspace.focused().unwrap();
        let split_tab = workspace.focused_tab().unwrap().id();
        workspace.toggle_floating(|| "/tmp/float".into(), size(1000.0, 800.0));
        let floating = workspace.focused();
        workspace.toggle_zoom(floating.unwrap());

        assert!(workspace.close_tab(split, split_tab));
        assert_eq!(workspace.focused(), floating);
        assert!(workspace.floating.as_ref().unwrap().is_maximized());

        let added = workspace.add_tab(None, new_session_id(), None, TabState::Live);
        assert_eq!(workspace.focused(), Some(added));
        assert!(!workspace.floating.as_ref().unwrap().is_maximized());
    }

    #[test]
    fn moving_a_split_tab_restores_the_floating_pane() {
        let mut workspace = Workspace::new("/tmp/left".into());
        let left = workspace.focused().unwrap();
        let tab = workspace.focused_tab().unwrap().id();
        let right = workspace
            .split(left, Axis::Horizontal, "/tmp/right".into())
            .unwrap();
        workspace.toggle_floating(|| "/tmp/float".into(), size(1000.0, 800.0));
        workspace.toggle_zoom(workspace.focused().unwrap());

        assert_eq!(
            workspace.move_tab(tab, TabDestination::InPane(right, TabIndex::Last)),
            Some((left, right))
        );
        assert_eq!(workspace.focused(), Some(right));
        assert!(!workspace.floating.as_ref().unwrap().is_maximized());
    }

    #[test]
    fn hidden_floating_tabs_reconcile_and_keep_their_session_order() {
        let mut workspace = Workspace::new("/tmp/split".into());
        let split = workspace.focused().unwrap();
        let split_session = workspace.focused_tab().unwrap().session.clone();
        let area = size(1000.0, 800.0);
        workspace.toggle_floating(|| "/tmp/float".into(), area);
        let floating = workspace.focused().unwrap();
        let old_tab = workspace.focused_tab().unwrap().id();
        let live = session_with_status("live", 0, ProgramState::Blocked, false);
        workspace.add_tab(Some(floating), live.0.clone(), None, TabState::Live);
        let active = workspace.focused_tab().unwrap().id();
        let frame = workspace.floating.as_ref().unwrap().frame;
        workspace.toggle_zoom(floating);
        workspace.hide_floating();

        let existing_split = session_with_status(&split_session.0, 0, ProgramState::Done, true);
        let live_session = live.0.clone();
        let sessions = BTreeMap::from([existing_split, live]);
        let replacement = SessionId("restored".into());
        workspace.reconcile_sessions(&sessions, || replacement.clone());

        let pane = workspace.pane(floating).unwrap();
        assert_eq!(pane.active_id(), active);
        assert_eq!(pane.active_tab().session, live_session);
        assert_eq!(pane.active_tab().state, TabState::Live);
        assert_eq!(pane.tabs()[0].id(), old_tab);
        assert_eq!(
            pane.tabs()[0].waiting_shell(),
            Some((&replacement, &Restore::shell_in("/tmp/float".into())))
        );
        assert_eq!(
            workspace.next_waiting_session(&sessions),
            Some(&live_session)
        );
        assert!(workspace.sessions_without_tabs(&sessions).is_empty());
        assert!(!workspace.floating.as_ref().unwrap().visible);
        assert_eq!(workspace.focused(), Some(split));
        workspace.focus_pane(floating);
        let floating = workspace.floating.as_ref().unwrap();
        assert!(!floating.is_maximized());
        assert_eq!(floating.frame, frame);
    }

    #[test]
    fn hiding_floating_from_an_empty_split_uses_empty_workspace_focus() {
        let mut workspace = Workspace::new("/tmp/split".into());
        let split = workspace.focused().unwrap();
        let split_tab = workspace.focused_tab().unwrap().id();
        let area = size(1000.0, 800.0);
        workspace.toggle_floating(|| "/tmp/float".into(), area);
        let floating = workspace.focused().unwrap();
        let floating_tab = workspace.focused_tab().unwrap().id();

        assert!(workspace.close_tab(split, split_tab));
        assert_eq!(workspace.focused(), Some(floating));
        workspace.toggle_floating(|| panic!("existing pane"), area);
        assert_eq!(workspace.focused(), None);
        assert!(persistence::decode(&serde_json::to_vec(&workspace).unwrap()).is_ok());
        assert!(workspace.close_tab(floating, floating_tab));
        assert!(workspace.panes().is_empty());
        assert_eq!(workspace.focused(), None);
    }

    #[test]
    fn closing_the_last_split_pane_focuses_the_visible_floating_pane() {
        let mut workspace = Workspace::new("/tmp/split".into());
        let split = workspace.focused().unwrap();
        let split_tab = workspace.focused_tab().unwrap().id();
        workspace.toggle_floating(|| "/tmp/float".into(), size(1000.0, 800.0));
        let floating = workspace.focused().unwrap();
        workspace.focus_pane(split);

        assert!(workspace.close_tab(split, split_tab));
        assert_eq!(workspace.focused(), Some(floating));
    }

    #[test]
    fn closing_the_last_split_pane_leaves_a_hidden_floating_pane_unfocused() {
        let mut workspace = Workspace::new("/tmp/split".into());
        let split = workspace.focused().unwrap();
        let split_tab = workspace.focused_tab().unwrap().id();
        let area = size(1000.0, 800.0);
        workspace.toggle_floating(|| "/tmp/float".into(), area);
        workspace.toggle_floating(|| panic!("existing pane"), area);
        assert_eq!(workspace.focused(), Some(split));

        assert!(workspace.close_tab(split, split_tab));
        assert_eq!(workspace.focused(), None);
        assert!(!workspace.floating.as_ref().unwrap().visible);
    }

    #[test]
    fn closing_floating_tabs_restores_the_split_focus() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let left = workspace.focused().unwrap();
        let right = workspace
            .split(left, Axis::Horizontal, "/tmp/b".into())
            .unwrap();
        workspace.toggle_floating(|| "/tmp/float".into(), size(1000.0, 800.0));
        let floating = workspace.focused().unwrap();
        let initial = workspace.focused_tab().unwrap().id();
        workspace.add_tab(Some(floating), new_session_id(), None, TabState::Live);
        let second = workspace.focused_tab().unwrap().id();
        assert!(workspace.close_tab(floating, second));
        assert_eq!(workspace.focused_tab().unwrap().id(), initial);
        assert!(workspace.close_tab(floating, initial));
        assert!(workspace.floating.is_none());
        assert_eq!(workspace.focused(), Some(right));
    }

    #[test]
    fn split_operations_exclude_the_floating_pane() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let left = workspace.focused().unwrap();
        let split_tab = workspace.focused_tab().unwrap().id();
        workspace
            .split(left, Axis::Horizontal, "/tmp/b".into())
            .unwrap();
        workspace.toggle_floating(|| "/tmp/float".into(), size(1000.0, 800.0));
        let floating = workspace.focused().unwrap();
        let first = workspace.focused_tab().unwrap().id();
        workspace.add_tab(Some(floating), new_session_id(), None, TabState::Live);
        let root = workspace.root.clone();
        let before = workspace.floating.clone();

        assert_eq!(
            workspace.split(floating, Axis::Vertical, "/tmp/other".into()),
            None
        );
        assert_eq!(workspace.neighbor(floating, Direction::Left, &[]), None);
        assert!(!workspace.move_divider(floating, Direction::Left, |_, _| Some(1000.0)));
        assert_eq!(workspace.focus_step(true), None);
        assert_eq!(workspace.focused(), Some(floating));
        let destination = TabDestination::Beside(floating, Direction::Down);
        for tab in [split_tab, first] {
            assert!(!workspace.can_move_tab(tab, destination));
            assert_eq!(workspace.move_tab(tab, destination), None);
        }
        assert_eq!(workspace.root, root);
        assert_eq!(workspace.floating, before);

        assert_eq!(
            workspace.move_tab(first, TabDestination::InPane(floating, TabIndex::Last)),
            Some((floating, floating))
        );
        assert_eq!(workspace.pane(floating).unwrap().active_index(), 1);
    }

    #[test]
    fn floating_frame_clamps_move_resize_and_small_windows() {
        let area = size(1000.0, 800.0);
        let frame = FloatingFrame::lower_right(area);
        let moved = frame.dragged(area, point(900.0, -900.0), None);
        assert_eq!(
            moved.bounds(area),
            Rect::new(point(400.0, 0.0), size(600.0, 440.0))
        );
        let smaller = frame.dragged(area, point(-900.0, -900.0), Some(ResizeEdge::BottomRight));
        assert_eq!(
            smaller.bounds(area),
            Rect::new(point(384.0, 344.0), size(360.0, 200.0))
        );
        let bigger = frame.dragged(area, point(-900.0, -900.0), Some(ResizeEdge::TopLeft));
        assert_eq!(
            bigger.bounds(area),
            Rect::new(point(0.0, 0.0), size(984.0, 784.0))
        );
        let small = size(300.0, 100.0);
        assert_eq!(frame.bounds(small), Rect::new(point(0.0, 0.0), small));
        assert_eq!(frame.dragged(small, point(10.0, 10.0), None), frame);
    }
}
