use super::{
    DIVIDER_THICKNESS, ICON_BUTTON_SIZE, PANE_BORDER_WIDTH, PANE_CONTROL_COUNT, TAB_BAR_GAP,
    TAB_BAR_PADDING, TAB_MIN_WIDTH, Workspace,
    restore::Restore,
    tabs::{Pane, PaneId, Tab, TabState, new_session_id},
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const MIN_RATIO: f32 = 0.05;
const MIN_PANE_WIDTH: f32 = TAB_MIN_WIDTH
    + ICON_BUTTON_SIZE
    + TAB_BAR_PADDING * 2.0
    + TAB_BAR_GAP * (PANE_CONTROL_COUNT - 1) as f32
    + ICON_BUTTON_SIZE * (1 + PANE_CONTROL_COUNT) as f32
    + PANE_BORDER_WIDTH * 2.0;
const MIN_PANE_HEIGHT: f32 = 120.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Axis {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    fn axis(self) -> Axis {
        match self {
            Self::Left | Self::Right => Axis::Horizontal,
            Self::Up | Self::Down => Axis::Vertical,
        }
    }

    fn is_before(self) -> bool {
        matches!(self, Self::Left | Self::Up)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PaneRect {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl PaneRect {
    const UNIT: Self = Self {
        left: 0.0,
        top: 0.0,
        right: 1.0,
        bottom: 1.0,
    };

    fn touches(self, other: Self, direction: Direction) -> bool {
        let (aligned, overlap) = match direction {
            Direction::Left => (self.left == other.right, self.vertical_overlap(other)),
            Direction::Right => (self.right == other.left, self.vertical_overlap(other)),
            Direction::Up => (self.top == other.bottom, self.horizontal_overlap(other)),
            Direction::Down => (self.bottom == other.top, self.horizontal_overlap(other)),
        };
        aligned && overlap
    }

    fn horizontal_overlap(self, other: Self) -> bool {
        self.left.max(other.left) < self.right.min(other.right)
    }

    fn vertical_overlap(self, other: Self) -> bool {
        self.top.max(other.top) < self.bottom.min(other.bottom)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Node {
    Pane(Pane),
    Split(Split),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Split {
    axis: Axis,
    ratio: f32,
    first: Box<Node>,
    second: Box<Node>,
}

impl Split {
    pub fn axis(&self) -> Axis {
        self.axis
    }

    pub fn ratio(&self) -> f32 {
        self.ratio
    }

    pub fn first(&self) -> &Node {
        &self.first
    }

    pub fn second(&self) -> &Node {
        &self.second
    }
}

pub type NodePath = Vec<bool>;

impl Workspace {
    pub(super) fn close_pane(&mut self, target: PaneId) -> Option<Pane> {
        if self.is_floating(target) {
            return Some(self.remove_floating());
        }
        let order: Vec<_> = self.split_panes().iter().map(|pane| pane.id()).collect();
        let index = order.iter().position(|id| *id == target)?;
        let root = self.root.take().expect("workspace has split panes");
        let mut removed = None;
        self.root = root.without(target, &mut removed);
        let remaining: Vec<_> = order.into_iter().filter(|id| *id != target).collect();
        let next = remaining
            .get(
                index
                    .saturating_sub(1)
                    .min(remaining.len().saturating_sub(1)),
            )
            .copied();
        self.split_pane_closed(target, next);
        removed
    }

    pub(super) fn split_panes(&self) -> Vec<&Pane> {
        let mut panes = Vec::new();
        if let Some(root) = &self.root {
            root.collect(&mut panes);
        }
        panes
    }
    pub fn root(&self) -> Option<&Node> {
        self.root.as_ref()
    }
    fn pane_rectangles(&self) -> Vec<(PaneId, PaneRect)> {
        let mut rectangles = Vec::new();
        if let Some(root) = &self.root {
            root.collect_rectangles(PaneRect::UNIT, &mut rectangles);
        }
        rectangles
    }

    pub fn neighbor(
        &self,
        pane: PaneId,
        direction: Direction,
        recent_focus: &[PaneId],
    ) -> Option<PaneId> {
        let rectangles = self.pane_rectangles();
        let (_, focused) = rectangles.iter().find(|(id, _)| *id == pane)?;
        let candidates = rectangles
            .iter()
            .filter(|(id, rect)| *id != pane && focused.touches(*rect, direction))
            .map(|(id, _)| *id);
        candidates.min_by_key(|id| {
            recent_focus
                .iter()
                .position(|recent| recent == id)
                .unwrap_or(recent_focus.len())
        })
    }
    pub fn split(&mut self, target: PaneId, axis: Axis, cwd: PathBuf) -> Option<PaneId> {
        self.root.as_ref()?.find(target)?;
        let tab = self.allocate_tab(
            new_session_id(),
            Some(Restore::shell_in(cwd)),
            TabState::Waiting,
        );
        let side = match axis {
            Axis::Horizontal => Direction::Right,
            Axis::Vertical => Direction::Down,
        };
        Some(self.split_with(target, side, tab))
    }

    pub(super) fn split_with(&mut self, target: PaneId, side: Direction, tab: Tab) -> PaneId {
        let id = self.allocate_pane();
        let node = self
            .root
            .as_mut()
            .and_then(|root| root.find_node_mut(target))
            .expect("split target exists");
        let Node::Pane(existing) = node.clone() else {
            unreachable!()
        };
        let existing = Box::new(Node::Pane(existing));
        let new = Box::new(Node::Pane(Pane::with_tab(id, tab)));
        let (first, second) = if side.is_before() {
            (new, existing)
        } else {
            (existing, new)
        };
        *node = Node::Split(Split {
            axis: side.axis(),
            ratio: 0.5,
            first,
            second,
        });
        self.focus_pane(id);
        id
    }
    pub fn move_divider_to(&mut self, path: &[bool], position: f32, extent: f32) -> bool {
        let Some(Node::Split(Split {
            axis,
            ratio,
            first,
            second,
        })) = self.root.as_mut().and_then(|root| root.at_mut(path))
        else {
            return false;
        };
        if extent <= 0.0 {
            return false;
        }
        let current = *ratio * extent;
        let min = first.minimum_extent(*axis).min(current);
        let max = (extent - DIVIDER_THICKNESS - second.minimum_extent(*axis)).max(current);
        let next = (position.clamp(min, max) / extent).clamp(MIN_RATIO, 1.0 - MIN_RATIO);
        let changed = next != *ratio;
        *ratio = next;
        changed
    }

    pub fn move_divider(
        &mut self,
        pane: PaneId,
        direction: Direction,
        split_extent: impl FnOnce(&[bool], Axis) -> Option<f32>,
    ) -> bool {
        let mut path = NodePath::new();
        let axis = direction.axis();
        let Some(ratio) = self
            .root
            .as_ref()
            .and_then(|root| root.enclosing_split(pane, axis, &mut path))
        else {
            return false;
        };
        let Some(extent) = split_extent(&path, axis) else {
            return false;
        };
        let delta = if direction.is_before() { -0.05 } else { 0.05 };
        self.move_divider_to(&path, (ratio + delta) * extent, extent)
    }
}

impl Node {
    pub(super) fn from_stored_split(axis: Axis, ratio: f32, first: Node, second: Node) -> Self {
        Self::Split(Split {
            axis,
            ratio,
            first: Box::new(first),
            second: Box::new(second),
        })
    }

    fn collect<'a>(&'a self, out: &mut Vec<&'a Pane>) {
        match self {
            Node::Pane(pane) => out.push(pane),
            Node::Split(Split { first, second, .. }) => {
                first.collect(out);
                second.collect(out);
            }
        }
    }

    fn collect_rectangles(&self, rect: PaneRect, out: &mut Vec<(PaneId, PaneRect)>) {
        match self {
            Self::Pane(pane) => out.push((pane.id(), rect)),
            Self::Split(Split {
                axis,
                ratio,
                first,
                second,
            }) => {
                let ratio = f64::from(*ratio);
                let (a, b) = match axis {
                    Axis::Horizontal => {
                        let x = rect.left + (rect.right - rect.left) * ratio;
                        (PaneRect { right: x, ..rect }, PaneRect { left: x, ..rect })
                    }
                    Axis::Vertical => {
                        let y = rect.top + (rect.bottom - rect.top) * ratio;
                        (PaneRect { bottom: y, ..rect }, PaneRect { top: y, ..rect })
                    }
                };
                first.collect_rectangles(a, out);
                second.collect_rectangles(b, out);
            }
        }
    }

    fn minimum_extent(&self, axis: Axis) -> f32 {
        match self {
            Self::Pane(_) => match axis {
                Axis::Horizontal => MIN_PANE_WIDTH,
                Axis::Vertical => MIN_PANE_HEIGHT,
            },
            Self::Split(Split {
                axis: split_axis,
                ratio,
                first,
                second,
            }) => {
                let first_extent = first.minimum_extent(axis);
                let second_extent = second.minimum_extent(axis);
                if axis == *split_axis {
                    (first_extent / ratio).max((second_extent + DIVIDER_THICKNESS) / (1.0 - ratio))
                } else {
                    first_extent.max(second_extent)
                }
            }
        }
    }

    fn enclosing_split(&self, pane: PaneId, axis: Axis, path: &mut NodePath) -> Option<f32> {
        let Self::Split(Split {
            axis: split_axis,
            ratio,
            first,
            second,
        }) = self
        else {
            return None;
        };
        let (child, in_second) = if first.find(pane).is_some() {
            (first, false)
        } else if second.find(pane).is_some() {
            (second, true)
        } else {
            return None;
        };
        path.push(in_second);
        if let Some(ratio) = child.enclosing_split(pane, axis, path) {
            return Some(ratio);
        }
        path.pop();
        (*split_axis == axis).then_some(*ratio)
    }

    pub(super) fn find(&self, id: PaneId) -> Option<&Pane> {
        match self {
            Node::Pane(pane) => (pane.id() == id).then_some(pane),
            Node::Split(Split { first, second, .. }) => first.find(id).or_else(|| second.find(id)),
        }
    }

    pub(super) fn find_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        match self {
            Node::Pane(pane) => (pane.id() == id).then_some(pane),
            Node::Split(Split { first, second, .. }) => {
                first.find_mut(id).or_else(|| second.find_mut(id))
            }
        }
    }

    fn find_node_mut(&mut self, id: PaneId) -> Option<&mut Node> {
        match self {
            Node::Pane(pane) if pane.id() == id => Some(self),
            Node::Pane(_) => None,
            Node::Split(Split { first, second, .. }) => {
                if first.find(id).is_some() {
                    first.find_node_mut(id)
                } else {
                    second.find_node_mut(id)
                }
            }
        }
    }

    fn at_mut(&mut self, path: &[bool]) -> Option<&mut Node> {
        let Some((step, rest)) = path.split_first() else {
            return Some(self);
        };
        match self {
            Node::Split(Split { first, second, .. }) => {
                if *step { second } else { first }.at_mut(rest)
            }
            Node::Pane(_) => None,
        }
    }

    fn without(self, target: PaneId, removed: &mut Option<Pane>) -> Option<Node> {
        match self {
            Node::Pane(pane) if pane.id() == target => {
                *removed = Some(pane);
                None
            }
            Node::Pane(_) => Some(self),
            Node::Split(Split {
                axis,
                ratio,
                first,
                second,
            }) => match (
                first.without(target, removed),
                second.without(target, removed),
            ) {
                (Some(first), Some(second)) => Some(Node::Split(Split {
                    axis,
                    ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                })),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            },
        }
    }

    pub(super) fn for_each_pane_mut(&mut self, visit: &mut impl FnMut(&mut Pane)) {
        match self {
            Self::Pane(pane) => visit(pane),
            Self::Split(Split { first, second, .. }) => {
                first.for_each_pane_mut(visit);
                second.for_each_pane_mut(visit);
            }
        }
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        match self {
            Node::Pane(_) => Ok(()),
            Node::Split(Split {
                ratio,
                first,
                second,
                ..
            }) => {
                if !(MIN_RATIO..=1.0 - MIN_RATIO).contains(ratio) {
                    return Err(format!("split ratio {ratio} is out of range"));
                }
                first.validate()?;
                second.validate()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_is_clamped_at_the_addressed_split() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let first = workspace.focused().unwrap();
        let second = workspace
            .split(first, Axis::Horizontal, "/tmp/a".into())
            .unwrap();
        workspace
            .split(second, Axis::Vertical, "/tmp/a".into())
            .unwrap();
        workspace.move_divider_to(&[true], 9900.0, 10000.0);
        workspace.move_divider_to(&[], 3000.0, 10000.0);
        let Some(Node::Split(split)) = workspace.root() else {
            panic!()
        };
        assert_eq!(split.ratio(), 0.3);
        let Node::Split(split) = split.second() else {
            panic!()
        };
        assert_eq!(split.ratio(), 1.0 - MIN_RATIO);
    }

    #[test]
    fn divider_keeps_both_panes_wide_enough_for_the_tab_strip() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let first = workspace.focused().unwrap();
        workspace
            .split(first, Axis::Horizontal, "/tmp/b".into())
            .unwrap();

        assert!(workspace.move_divider_to(&[], 50.0, 1000.0));
        assert_eq!(
            workspace.pane_rectangles()[0].1.right as f32,
            MIN_PANE_WIDTH / 1000.0
        );

        assert!(workspace.move_divider_to(&[], 980.0, 1000.0));
        assert_eq!(
            workspace.pane_rectangles()[0].1.right as f32,
            (1000.0 - DIVIDER_THICKNESS - MIN_PANE_WIDTH) / 1000.0
        );
    }

    #[test]
    fn divider_leaves_room_for_a_nested_split_at_its_current_ratio() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let first = workspace.focused().unwrap();
        workspace
            .split(first, Axis::Horizontal, "/tmp/b".into())
            .unwrap();
        workspace
            .split(first, Axis::Horizontal, "/tmp/c".into())
            .unwrap();
        assert!(workspace.move_divider_to(&[false], 1500.0, 2000.0));

        assert!(workspace.move_divider_to(&[], 50.0, 4000.0));
        let panes = workspace.pane_rectangles();
        assert_eq!(
            panes[1].1.right as f32,
            (MIN_PANE_WIDTH + DIVIDER_THICKNESS) / (4000.0 * 0.25)
        );
    }

    #[test]
    fn divider_uses_the_larger_width_of_a_perpendicular_split() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let first = workspace.focused().unwrap();
        workspace
            .split(first, Axis::Horizontal, "/tmp/b".into())
            .unwrap();
        workspace
            .split(first, Axis::Vertical, "/tmp/c".into())
            .unwrap();
        workspace
            .split(first, Axis::Horizontal, "/tmp/d".into())
            .unwrap();

        assert!(workspace.move_divider_to(&[], 50.0, 2400.0));
        let panes = workspace.pane_rectangles();
        let minimum_ratio = (MIN_PANE_WIDTH + DIVIDER_THICKNESS) / (2400.0 * 0.5);
        assert_eq!(panes[1].1.right as f32, minimum_ratio);
        assert_eq!(panes[2].1.right as f32, minimum_ratio);
    }

    #[test]
    fn divider_stays_put_when_both_panes_are_below_the_minimum() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let first = workspace.focused().unwrap();
        workspace
            .split(first, Axis::Horizontal, "/tmp/b".into())
            .unwrap();

        assert!(!workspace.move_divider_to(&[], 50.0, 400.0));
        assert!(!workspace.move_divider_to(&[], 350.0, 400.0));
        assert_eq!(workspace.pane_rectangles()[0].1.right, 0.5);
    }

    #[test]
    fn divider_moves_toward_a_pane_below_the_minimum_and_not_away_from_it() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let first = workspace.focused().unwrap();
        workspace
            .split(first, Axis::Horizontal, "/tmp/b".into())
            .unwrap();
        assert!(workspace.move_divider_to(&[], 400.0, 4000.0));

        assert!(!workspace.move_divider_to(&[], 50.0, 1000.0));
        assert!(workspace.move_divider_to(&[], 150.0, 1000.0));
        assert_eq!(workspace.pane_rectangles()[0].1.right as f32, 0.150);
        assert!(workspace.move_divider_to(&[], 500.0, 600.0));
        assert_eq!(
            workspace.pane_rectangles()[0].1.right as f32,
            (600.0 - DIVIDER_THICKNESS - MIN_PANE_WIDTH) / 600.0
        );
    }

    #[test]
    fn pane_rectangles_use_nested_split_ratios_in_layout_order() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let left = workspace.focused().unwrap();
        let top = workspace
            .split(left, Axis::Horizontal, "/tmp/b".into())
            .unwrap();
        let bottom = workspace
            .split(top, Axis::Vertical, "/tmp/c".into())
            .unwrap();
        workspace.move_divider_to(&[], 600.0, 2400.0);
        workspace.move_divider_to(&[true], 750.0, 1000.0);

        let rect = |left, top, right, bottom| PaneRect {
            left,
            top,
            right,
            bottom,
        };
        assert_eq!(
            workspace.pane_rectangles(),
            [
                (left, rect(0.0, 0.0, 0.25, 1.0)),
                (top, rect(0.25, 0.0, 1.0, 0.75)),
                (bottom, rect(0.25, 0.75, 1.0, 1.0)),
            ]
        );
    }

    #[test]
    fn adjacent_panes_use_focus_recency_then_layout_order() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let left = workspace.focused().unwrap();
        let top_right = workspace
            .split(left, Axis::Horizontal, "/tmp/b".into())
            .unwrap();
        let bottom_right = workspace
            .split(top_right, Axis::Vertical, "/tmp/c".into())
            .unwrap();

        assert_eq!(
            workspace.neighbor(left, Direction::Right, &[]),
            Some(top_right)
        );
        assert_eq!(
            workspace.neighbor(left, Direction::Right, &[left, bottom_right, top_right]),
            Some(bottom_right)
        );
        assert_eq!(
            workspace.neighbor(bottom_right, Direction::Up, &[left]),
            Some(top_right)
        );
        assert_eq!(
            workspace.neighbor(left, Direction::Left, &[top_right]),
            None
        );
        assert_eq!(workspace.neighbor(left, Direction::Down, &[]), None);

        workspace
            .split(left, Axis::Vertical, "/tmp/d".into())
            .unwrap();
        assert_eq!(
            workspace.neighbor(left, Direction::Right, &[bottom_right]),
            Some(top_right)
        );
    }

    #[test]
    fn divider_moves_only_the_nearest_split_of_matching_axis_and_stops_at_both_limits() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let left = workspace.focused().unwrap();
        let top_right = workspace
            .split(left, Axis::Horizontal, "/tmp/b".into())
            .unwrap();
        let bottom_right = workspace
            .split(top_right, Axis::Vertical, "/tmp/c".into())
            .unwrap();
        let far_right = workspace
            .split(bottom_right, Axis::Horizontal, "/tmp/d".into())
            .unwrap();
        let extent = 10000.0;
        workspace.move_divider_to(&[true], 9600.0, extent);
        workspace.move_divider_to(&[true, true], 700.0, extent);
        let split_extent = |path: &[bool], axis| match (path, axis) {
            ([true], Axis::Vertical) | ([true, true], Axis::Horizontal) => Some(extent),
            _ => None,
        };

        assert!(!workspace.move_divider(left, Direction::Down, split_extent));
        assert!(workspace.move_divider(far_right, Direction::Right, split_extent));
        assert!((workspace.pane_rectangles()[3].1.left - 0.56).abs() < 1e-7);
        assert!(workspace.move_divider(far_right, Direction::Left, split_extent));
        assert!(workspace.move_divider(far_right, Direction::Left, split_extent));
        assert!(!workspace.move_divider(far_right, Direction::Left, split_extent));
        assert!(workspace.move_divider(far_right, Direction::Up, split_extent));
        assert!((workspace.pane_rectangles()[1].1.bottom - 0.90).abs() < 1e-7);
        assert!(workspace.move_divider(far_right, Direction::Down, split_extent));
        assert!(!workspace.move_divider(far_right, Direction::Down, split_extent));

        let rectangles = workspace.pane_rectangles();
        assert_eq!(rectangles[0].1.right, 0.5);
        assert_eq!(rectangles[1].1.bottom, f64::from(1.0 - MIN_RATIO));
        assert_eq!(rectangles[3].1.left, 0.5 + 0.5 * f64::from(MIN_RATIO));
    }

    #[test]
    fn keyboard_divider_movement_uses_the_measured_extent() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let first = workspace.focused().unwrap();
        let second = workspace
            .split(first, Axis::Vertical, "/tmp/b".into())
            .unwrap();
        let split_extent = |path: &[bool], axis| match (path, axis) {
            ([], Axis::Vertical) => Some(250.0),
            _ => None,
        };

        assert!(workspace.move_divider(second, Direction::Down, split_extent));
        assert_eq!(workspace.pane_rectangles()[0].1.bottom as f32, 0.504);
        assert!(!workspace.move_divider(second, Direction::Down, split_extent));
        assert!(workspace.move_divider(second, Direction::Up, split_extent));
        assert_eq!(workspace.pane_rectangles()[0].1.bottom as f32, 0.480);
        assert!(!workspace.move_divider(second, Direction::Up, split_extent));
    }
}
