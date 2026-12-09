use super::{
    DIVIDER_THICKNESS, ICON_BUTTON_SIZE, PANE_BORDER_WIDTH, PANE_CONTROL_COUNT, TAB_BAR_PADDING,
    Workspace,
    restore::Restore,
    sidebar::{MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH},
    tabs::{Pane, PaneId, Tab, TabState, new_session_id},
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const COMPACT_TAB_WIDTH: f32 = 60.0;
const TAB_BAR_MIN_PANE_WIDTH: f32 =
    COMPACT_TAB_WIDTH + ICON_BUTTON_SIZE * 2.0 + TAB_BAR_PADDING * 2.0 + PANE_BORDER_WIDTH * 2.0;
const OVERLAY_INSET: f32 = 4.0;
const OVERLAY_BORDER_WIDTH: f32 = 1.0;
const OVERLAY_PADDING: f32 = 4.0;
const OVERLAY_GAP: f32 = 4.0;
const PANE_CONTROLS_MIN_PANE_WIDTH: f32 = PANE_BORDER_WIDTH * 2.0
    + OVERLAY_INSET * 2.0
    + OVERLAY_BORDER_WIDTH * 2.0
    + OVERLAY_PADDING * 2.0
    + ICON_BUTTON_SIZE * PANE_CONTROL_COUNT as f32
    + OVERLAY_GAP * (PANE_CONTROL_COUNT - 1) as f32;
const FIND_FIELD_MIN_WIDTH: f32 = 88.0;
const FIND_NOT_FOUND_LABEL_WIDTH: f32 = 57.0;
const FIND_BAR_BUTTON_COUNT: f32 = 3.0;
const FIND_BAR_GAP_COUNT: f32 = 4.0;
const FIND_BAR_MIN_PANE_WIDTH: f32 = PANE_BORDER_WIDTH * 2.0
    + OVERLAY_INSET * 2.0
    + OVERLAY_BORDER_WIDTH * 2.0
    + OVERLAY_PADDING * 2.0
    + FIND_FIELD_MIN_WIDTH
    + FIND_NOT_FOUND_LABEL_WIDTH
    + ICON_BUTTON_SIZE * FIND_BAR_BUTTON_COUNT
    + OVERLAY_GAP * FIND_BAR_GAP_COUNT;
pub const MIN_PANE_WIDTH: f32 = TAB_BAR_MIN_PANE_WIDTH
    .max(PANE_CONTROLS_MIN_PANE_WIDTH)
    .max(FIND_BAR_MIN_PANE_WIDTH);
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

    fn ratios_changed(&self, previous: &mut impl Iterator<Item = f32>) -> bool {
        Some(self.ratio) != previous.next()
            || [self.first(), self.second()]
                .into_iter()
                .any(|child| matches!(child, Node::Split(split) if split.ratios_changed(previous)))
    }

    fn child_span(&self, axis: Axis, origin: f32, extent: f32, in_second: bool) -> (f32, f32) {
        if self.axis != axis {
            return (origin, extent);
        }
        let (first, second) = child_extents(extent, self.ratio);
        if in_second {
            (origin + first + DIVIDER_THICKNESS, second)
        } else {
            (origin, first)
        }
    }

    fn move_divider_in(
        &mut self,
        path: &[bool],
        axis: Axis,
        position: f32,
        origin: f32,
        extent: f32,
    ) -> (bool, f32) {
        let Some((&in_second, rest)) = path.split_first() else {
            if position == origin + extent * self.ratio {
                return (false, 0.0);
            }
            return self.move_divider_to(position - origin, extent, None);
        };
        let (child_origin, child_extent) = self.child_span(axis, origin, extent, in_second);
        let child = if in_second {
            &mut self.second
        } else {
            &mut self.first
        };
        let Node::Split(child) = &mut **child else {
            return (false, 0.0);
        };
        let (changed, remaining) =
            child.move_divider_in(rest, axis, position, child_origin, child_extent);
        if self.axis == axis && ((in_second && remaining < 0.0) || (!in_second && remaining > 0.0))
        {
            let position = self.ratio * extent + remaining;
            let (pushed, remaining) = self.move_divider_to(position, extent, Some(rest));
            (changed || pushed, remaining)
        } else {
            (changed, remaining)
        }
    }

    fn move_divider_to(
        &mut self,
        position: f32,
        extent: f32,
        growing_toward: Option<&[bool]>,
    ) -> (bool, f32) {
        if extent <= 0.0 {
            return (false, 0.0);
        }
        let requested_ratio = position / extent;
        if requested_ratio == self.ratio {
            return (false, 0.0);
        }

        let (old_first, old_second) = child_extents(extent, self.ratio);
        let mut child_minimums = Vec::new();
        let shrinking_first = requested_ratio < self.ratio;
        let (shrinking, shrinking_extent, growing, growing_extent) = if shrinking_first {
            (&mut self.first, old_first, &mut self.second, old_second)
        } else {
            (&mut self.second, old_second, &mut self.first, old_first)
        };
        let minimum =
            shrinking.minimum_resize_extent(self.axis, shrinking_extent, &mut child_minimums);
        let minimum_limit = if shrinking_extent <= minimum {
            self.ratio
        } else if shrinking_first {
            first_minimum_ratio(extent, minimum)
        } else {
            second_minimum_ratio(extent, minimum)
        };
        let ratio = if shrinking_first {
            requested_ratio.max(minimum_limit)
        } else {
            requested_ratio.min(minimum_limit)
        };
        let remaining = if ratio == minimum_limit {
            let remaining = position - extent * ratio;
            if shrinking_first {
                remaining.min(0.0)
            } else {
                remaining.max(0.0)
            }
        } else {
            0.0
        };
        if ratio == self.ratio {
            return (false, remaining);
        }

        let (first, second) = child_extents(extent, ratio);
        let (new_shrinking, new_growing) = if shrinking_first {
            (first, second)
        } else {
            (second, first)
        };
        shrinking.resize_from_edge(
            self.axis,
            !shrinking_first,
            shrinking_extent,
            new_shrinking,
            &mut child_minimums,
            None,
        );
        growing.minimum_resize_extent(self.axis, growing_extent, &mut child_minimums);
        growing.resize_from_edge(
            self.axis,
            shrinking_first,
            growing_extent,
            new_growing,
            &mut child_minimums,
            growing_toward,
        );
        self.ratio = ratio;
        (true, remaining)
    }
}

fn child_extents(extent: f32, ratio: f32) -> (f32, f32) {
    let first = extent * ratio;
    (first, (extent - first - DIVIDER_THICKNESS).max(0.0))
}

struct ChildMinimums {
    first: f32,
    second: f32,
}

impl ChildMinimums {
    fn ratio_limits(&self, extent: f32) -> (f32, f32) {
        (
            first_minimum_ratio(extent, self.first).max(0.0_f32.next_up()),
            second_minimum_ratio(extent, self.second).min(1.0_f32.next_down()),
        )
    }

    fn minimum_resize_extent(&self) -> f32 {
        let mut extent =
            (self.first + DIVIDER_THICKNESS + self.second).max(DIVIDER_THICKNESS.next_up());
        loop {
            let (min, max) = self.ratio_limits(extent);
            if min <= max {
                return extent;
            }
            extent = extent.next_up();
        }
    }
}

fn first_minimum_ratio(extent: f32, minimum: f32) -> f32 {
    let ratio = minimum / extent;
    if extent * ratio < minimum {
        ratio.next_up()
    } else {
        ratio
    }
}

fn second_minimum_ratio(extent: f32, minimum: f32) -> f32 {
    let mut reserved = minimum + DIVIDER_THICKNESS;
    if reserved - DIVIDER_THICKNESS < minimum {
        reserved = reserved.next_up();
    }
    let mut ratio = (extent - reserved) / extent;
    while ratio > 0.0 && extent - extent * ratio - DIVIDER_THICKNESS < minimum {
        ratio = ratio.next_down();
    }
    ratio
}

pub type NodePath = Vec<bool>;

pub struct DividerDrag {
    path: NodePath,
    axis: Axis,
    grab_offset: f32,
    layout: SplitLayout,
    previous_ratios: Vec<f32>,
}

pub struct SidebarResize {
    initial_width: f32,
    layout: Option<SplitLayout>,
    previous_ratios: Vec<f32>,
}

impl DividerDrag {
    pub fn path(&self) -> &[bool] {
        &self.path
    }

    pub fn axis(&self) -> Axis {
        self.axis
    }
}

struct SplitLayout {
    axis: Axis,
    ratio: f32,
    children: [NodeLayout; 2],
}

enum NodeLayout {
    Pane(PaneId),
    Split(Box<SplitLayout>),
}

impl SplitLayout {
    fn capture(split: &Split) -> Self {
        Self {
            axis: split.axis,
            ratio: split.ratio,
            children: [
                NodeLayout::capture(&split.first),
                NodeLayout::capture(&split.second),
            ],
        }
    }

    fn matches(&self, split: &Split) -> bool {
        self.axis == split.axis
            && self.children[0].matches(&split.first)
            && self.children[1].matches(&split.second)
    }

    fn restore_ratios(&self, split: &mut Split, previous: &mut Vec<f32>) {
        previous.push(std::mem::replace(&mut split.ratio, self.ratio));
        for (layout, child) in self
            .children
            .iter()
            .zip([&mut *split.first, &mut *split.second])
        {
            if let (NodeLayout::Split(layout), Node::Split(child)) = (layout, child) {
                layout.restore_ratios(child, previous);
            }
        }
    }
}

impl NodeLayout {
    fn capture(node: &Node) -> Self {
        match node {
            Node::Pane(pane) => Self::Pane(pane.id()),
            Node::Split(split) => Self::Split(Box::new(SplitLayout::capture(split))),
        }
    }

    fn matches(&self, node: &Node) -> bool {
        match (self, node) {
            (Self::Pane(id), Node::Pane(pane)) => *id == pane.id(),
            (Self::Split(layout), Node::Split(split)) => layout.matches(split),
            _ => false,
        }
    }
}

impl Workspace {
    pub fn sidebar_width(&self, window_width: f32) -> f32 {
        self.sidebar_width.min(sidebar_window_limit(window_width))
    }

    pub fn begin_sidebar_resize(&self) -> SidebarResize {
        SidebarResize {
            initial_width: self.sidebar_width,
            layout: match (&self.root, self.zoomed()) {
                (Some(Node::Split(split)), None) => Some(SplitLayout::capture(split)),
                _ => None,
            },
            previous_ratios: Vec::new(),
        }
    }

    pub fn resize_sidebar(
        &mut self,
        drag: &mut SidebarResize,
        delta: f32,
        window_width: f32,
    ) -> Option<bool> {
        if delta.is_nan() || !window_width.is_finite() || window_width <= 0.0 {
            return Some(false);
        }
        let limit = sidebar_window_limit(window_width);
        let start = drag.initial_width.min(limit);
        let minimum = MIN_SIDEBAR_WIDTH.min(limit);
        let mut width = (start + delta).clamp(minimum, limit);
        let mut panes_changed = false;
        let zoomed = self.zoomed().is_some();
        match (&drag.layout, &mut self.root, zoomed) {
            (Some(layout), Some(root @ Node::Split(_)), false) => {
                let Node::Split(split) = root else {
                    unreachable!()
                };
                if !layout.matches(split) {
                    return None;
                }
                drag.previous_ratios.clear();
                layout.restore_ratios(split, &mut drag.previous_ratios);
                let start_extent = window_width - start;
                let mut child_minimums = Vec::new();
                let minimum_extent =
                    root.minimum_resize_extent(Axis::Horizontal, start_extent, &mut child_minimums);
                width = width.min((window_width - minimum_extent).max(start));
                if width != start {
                    root.resize_from_edge(
                        Axis::Horizontal,
                        true,
                        start_extent,
                        window_width - width,
                        &mut child_minimums,
                        None,
                    );
                }
                let Node::Split(split) = root else {
                    unreachable!()
                };
                panes_changed = split.ratios_changed(&mut drag.previous_ratios.iter().copied());
            }
            (None, Some(Node::Split(_)), false) | (Some(_), _, _) => return None,
            (None, _, _) => {}
        }
        let width = if width == start {
            drag.initial_width
        } else {
            width
        };
        let sidebar_changed = width != self.sidebar_width;
        self.sidebar_width = width;
        Some(sidebar_changed || panes_changed)
    }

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
    pub fn move_divider_to(&mut self, path: &[bool], position: f32, root_extent: f32) -> bool {
        let Some(root @ Node::Split(_)) = &mut self.root else {
            return false;
        };
        let Some(Node::Split(target)) = root.at(path) else {
            return false;
        };
        let axis = target.axis;
        let Node::Split(root) = root else {
            unreachable!()
        };
        if !root_extent.is_finite() || root_extent <= 0.0 || position.is_nan() {
            return false;
        }
        root.move_divider_in(path, axis, position, 0.0, root_extent)
            .0
    }

    pub fn begin_divider_drag(
        &self,
        path: NodePath,
        position: f32,
        root_extent: f32,
    ) -> Option<DividerDrag> {
        let root @ Node::Split(root_split) = self.root.as_ref()? else {
            return None;
        };
        let Node::Split(target) = root.at(&path)? else {
            return None;
        };
        let axis = target.axis;
        let (offset, extent) = root.split_span(&path, axis, root_extent)?;
        Some(DividerDrag {
            path,
            axis,
            grab_offset: position - (offset + extent * target.ratio),
            layout: SplitLayout::capture(root_split),
            previous_ratios: Vec::new(),
        })
    }

    pub fn drag_divider_to(
        &mut self,
        drag: &mut DividerDrag,
        position: f32,
        root_extent: f32,
    ) -> Option<bool> {
        let Node::Split(root) = self.root.as_mut()? else {
            return None;
        };
        if !drag.layout.matches(root) {
            return None;
        }
        let position = position - drag.grab_offset;
        if !root_extent.is_finite() || root_extent <= 0.0 || position.is_nan() {
            return Some(false);
        }

        drag.previous_ratios.clear();
        drag.layout.restore_ratios(root, &mut drag.previous_ratios);
        root.move_divider_in(&drag.path, drag.axis, position, 0.0, root_extent);
        let changed = root.ratios_changed(&mut drag.previous_ratios.iter().copied());
        Some(changed)
    }

    pub fn move_divider(
        &mut self,
        pane: PaneId,
        direction: Direction,
        root_extent: impl FnOnce(&[bool], Axis) -> Option<f32>,
    ) -> bool {
        let mut path = NodePath::new();
        let axis = direction.axis();
        let Some(root) = &self.root else {
            return false;
        };
        let Some(ratio) = root.enclosing_split(pane, axis, &mut path) else {
            return false;
        };
        let Some(root_extent) = root_extent(&path, axis) else {
            return false;
        };
        let (offset, extent) = root
            .split_span(&path, axis, root_extent)
            .expect("enclosing split exists");
        let delta = if direction.is_before() { -0.05 } else { 0.05 };
        self.move_divider_to(&path, offset + (ratio + delta) * extent, root_extent)
    }
}

fn sidebar_window_limit(window_width: f32) -> f32 {
    (window_width - MIN_PANE_WIDTH).clamp(0.0, MAX_SIDEBAR_WIDTH)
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

    fn minimum_resize_extent(
        &self,
        axis: Axis,
        extent: f32,
        child_minimums: &mut Vec<ChildMinimums>,
    ) -> f32 {
        match self {
            Self::Pane(_) => extent.min(match axis {
                Axis::Horizontal => MIN_PANE_WIDTH,
                Axis::Vertical => MIN_PANE_HEIGHT,
            }),
            Self::Split(split) => {
                if axis == split.axis {
                    let (first, second) = child_extents(extent, split.ratio);
                    let first = split
                        .first
                        .minimum_resize_extent(axis, first, child_minimums);
                    let second = split
                        .second
                        .minimum_resize_extent(axis, second, child_minimums);
                    let minimums = ChildMinimums { first, second };
                    let minimum = minimums.minimum_resize_extent().min(extent);
                    child_minimums.push(minimums);
                    minimum
                } else {
                    let first = split
                        .first
                        .minimum_resize_extent(axis, extent, child_minimums);
                    let second = split
                        .second
                        .minimum_resize_extent(axis, extent, child_minimums);
                    first.max(second)
                }
            }
        }
    }

    fn resize_from_edge(
        &mut self,
        axis: Axis,
        from_start: bool,
        old_extent: f32,
        extent: f32,
        child_minimums: &mut Vec<ChildMinimums>,
        growing_toward: Option<&[bool]>,
    ) {
        let Self::Split(split) = self else {
            return;
        };
        let next = growing_toward.and_then(<[bool]>::split_first);
        let (old_first, old_second, first, second) = if split.axis == axis {
            let minimums = child_minimums.pop().expect("split has child minimums");
            let (old_first, old_second) = child_extents(old_extent, split.ratio);
            if extent != old_extent && extent > DIVIDER_THICKNESS {
                let resize_first = match growing_toward {
                    None => from_start,
                    Some(_) => next.map_or(!from_start, |(&in_second, _)| !in_second),
                };
                let position = if resize_first {
                    old_first + (extent - old_extent)
                } else {
                    old_first
                };
                let (min, max) = minimums.ratio_limits(extent);
                let (min, max) = if min <= max {
                    (min, max)
                } else {
                    (0.0_f32.next_up(), 1.0_f32.next_down())
                };
                split.ratio = (position / extent).clamp(min, max);
            }
            let (first, second) = child_extents(extent, split.ratio);
            (old_first, old_second, first, second)
        } else {
            (old_extent, old_extent, extent, extent)
        };
        let (first_path, second_path) = match next {
            Some((&false, rest)) => (Some(rest), None),
            Some((&true, rest)) => (None, Some(rest)),
            None => (None, None),
        };
        split.second.resize_from_edge(
            axis,
            from_start,
            old_second,
            second,
            child_minimums,
            second_path,
        );
        split.first.resize_from_edge(
            axis,
            from_start,
            old_first,
            first,
            child_minimums,
            first_path,
        );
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

    fn at(&self, path: &[bool]) -> Option<&Node> {
        let Some((step, rest)) = path.split_first() else {
            return Some(self);
        };
        match self {
            Node::Split(Split { first, second, .. }) => if *step { second } else { first }.at(rest),
            Node::Pane(_) => None,
        }
    }

    fn split_span(&self, path: &[bool], axis: Axis, mut extent: f32) -> Option<(f32, f32)> {
        let mut node = self;
        let mut origin = 0.0;
        for &in_second in path {
            let Node::Split(split) = node else {
                return None;
            };
            (origin, extent) = split.child_span(axis, origin, extent, in_second);
            node = if in_second {
                split.second()
            } else {
                split.first()
            };
        }
        Some((origin, extent))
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
                if !(*ratio > 0.0 && *ratio < 1.0) {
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
    use crate::workspace::sidebar::DEFAULT_SIDEBAR_WIDTH;

    #[test]
    fn sidebar_width_respects_both_limits_and_reserves_space_for_the_pane() {
        let mut workspace = Workspace::new("/tmp/project".into());
        let mut drag = workspace.begin_sidebar_resize();
        assert_eq!(workspace.sidebar_width(1200.0), DEFAULT_SIDEBAR_WIDTH);
        assert_eq!(
            workspace.resize_sidebar(&mut drag, -500.0, 1200.0),
            Some(true)
        );
        assert_eq!(workspace.sidebar_width(1200.0), MIN_SIDEBAR_WIDTH);
        assert_eq!(
            workspace.resize_sidebar(&mut drag, 500.0, 1200.0),
            Some(true)
        );
        assert_eq!(workspace.sidebar_width(1200.0), MAX_SIDEBAR_WIDTH);

        let window = MIN_PANE_WIDTH + MIN_SIDEBAR_WIDTH + 16.0;
        assert_eq!(window - workspace.sidebar_width(window), MIN_PANE_WIDTH);
        let mut drag = workspace.begin_sidebar_resize();
        assert_eq!(
            workspace.resize_sidebar(&mut drag, 500.0, window),
            Some(false)
        );
        assert_eq!(workspace.sidebar_width(1200.0), MAX_SIDEBAR_WIDTH);
        assert_eq!(
            workspace.resize_sidebar(&mut drag, -8.0, window),
            Some(true)
        );
        assert_eq!(
            window - workspace.sidebar_width(window),
            MIN_PANE_WIDTH + 8.0
        );
        assert_eq!(
            workspace.sidebar_width(window),
            workspace.sidebar_width(1200.0)
        );
    }

    #[test]
    fn sidebar_drag_resizes_panes_from_the_edge_and_preserves_their_minimum_widths() {
        let mut workspace = Workspace::new("/tmp/project".into());
        workspace
            .split(PaneId(1), Axis::Horizontal, "/tmp/project".into())
            .unwrap();
        let window = DEFAULT_SIDEBAR_WIDTH + 640.0;
        let mut drag = workspace.begin_sidebar_resize();
        let widths = |workspace: &Workspace| {
            let Some(Node::Split(split)) = workspace.root() else {
                panic!("expected a split");
            };
            child_extents(window - workspace.sidebar_width(window), split.ratio())
        };
        let before = widths(&workspace);
        assert_eq!(
            workspace.resize_sidebar(&mut drag, 20.0, window),
            Some(true)
        );
        assert_eq!(widths(&workspace), (before.0 - 20.0, before.1));
        assert_eq!(
            workspace.resize_sidebar(&mut drag, 500.0, window),
            Some(true)
        );
        let (left, right) = widths(&workspace);
        assert!(left >= MIN_PANE_WIDTH && right >= MIN_PANE_WIDTH);
        assert!(
            window - workspace.sidebar_width(window)
                <= 2.0 * MIN_PANE_WIDTH + DIVIDER_THICKNESS + 0.001
        );
        assert_eq!(workspace.resize_sidebar(&mut drag, 0.0, window), Some(true));
        assert_eq!(widths(&workspace), before);
    }

    fn pane_widths(workspace: &Workspace, extent: f32) -> Vec<f32> {
        pane_sizes(workspace, Axis::Horizontal, extent)
    }

    fn pane_sizes(workspace: &Workspace, axis: Axis, extent: f32) -> Vec<f32> {
        fn collect(node: &Node, axis: Axis, extent: f32, sizes: &mut Vec<f32>) {
            match node {
                Node::Pane(_) => sizes.push(extent),
                Node::Split(split) => {
                    let (first, second) = if split.axis() == axis {
                        let first = extent * split.ratio();
                        (first, extent - first - DIVIDER_THICKNESS)
                    } else {
                        (extent, extent)
                    };
                    collect(split.first(), axis, first, sizes);
                    collect(split.second(), axis, second, sizes);
                }
            }
        }

        let mut sizes = Vec::new();
        collect(workspace.root().unwrap(), axis, extent, &mut sizes);
        sizes
    }

    #[test]
    fn a_pane_squeezed_to_nothing_by_a_small_window_comes_back_when_the_window_grows() {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let top = workspace.focused().unwrap();
        let bottom = workspace.split(top, Axis::Vertical, cwd.clone()).unwrap();
        let tall = 2800.0;
        assert!(workspace.move_divider_to(&[], tall - MIN_PANE_HEIGHT - DIVIDER_THICKNESS, tall));
        workspace
            .split(bottom, Axis::Vertical, cwd.clone())
            .unwrap();
        workspace.split(bottom, Axis::Vertical, cwd).unwrap();

        let short = 420.0;
        assert!(workspace.move_divider_to(&[], MIN_PANE_HEIGHT, short));
        assert!(workspace.move_divider_to(
            &[true],
            MIN_PANE_HEIGHT + DIVIDER_THICKNESS + 124.0,
            short
        ));

        let heights = pane_sizes(&workspace, Axis::Vertical, tall);
        assert!(heights.iter().all(|height| *height > 0.0), "{heights:?}");
    }

    #[test]
    fn a_region_too_small_for_its_panes_grows_without_shrinking_any_of_them() {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let top = workspace.focused().unwrap();
        let bottom = workspace.split(top, Axis::Vertical, cwd.clone()).unwrap();
        let tall = 2800.0;
        assert!(workspace.move_divider_to(&[], tall - MIN_PANE_HEIGHT - DIVIDER_THICKNESS, tall));
        let lower = workspace
            .split(bottom, Axis::Vertical, cwd.clone())
            .unwrap();
        workspace.split(lower, Axis::Vertical, cwd).unwrap();

        let short = 420.0;
        let lowest_divider =
            |sizes: &[f32]| sizes[0] + sizes[1] + sizes[2] + DIVIDER_THICKNESS * 2.0;
        let before = pane_sizes(&workspace, Axis::Vertical, short);
        let middle = before[0] + DIVIDER_THICKNESS + before[1];
        assert!(workspace.move_divider_to(&[true], middle - 1.7, short));

        let after = pane_sizes(&workspace, Axis::Vertical, short);
        assert!(after[0] < before[0], "{before:?} -> {after:?}");
        assert!(
            after[1..]
                .iter()
                .zip(&before[1..])
                .all(|(after, before)| after.max(0.0) >= before.max(0.0)),
            "{before:?} -> {after:?}"
        );
        assert!(
            (lowest_divider(&after) - lowest_divider(&before)).abs() < 0.001,
            "{before:?} -> {after:?}"
        );
    }

    fn assert_pane_widths(workspace: &Workspace, extent: f32, expected: &[f32]) {
        let actual = pane_widths(workspace, extent);
        assert_eq!(actual.len(), expected.len());
        assert!(
            actual.iter().zip(expected).all(|(actual, expected)| {
                (actual - expected).abs() < 0.001 && *actual >= MIN_PANE_WIDTH
            }),
            "expected {expected:?}, got {actual:?}"
        );
    }

    const THREE_COLUMN_EXTENT: f32 = 500.0 + 350.0 + 500.0 + 2.0 * DIVIDER_THICKNESS;

    fn three_columns(nested_first: bool) -> (Workspace, PaneId) {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let left = workspace.focused().unwrap();
        let right = workspace
            .split(left, Axis::Horizontal, cwd.clone())
            .unwrap();
        let middle = if nested_first {
            workspace.split(left, Axis::Horizontal, cwd).unwrap()
        } else {
            workspace.split(right, Axis::Horizontal, cwd).unwrap();
            right
        };
        let extent = THREE_COLUMN_EXTENT;
        let nested_extent = 850.0 + DIVIDER_THICKNESS;
        let outer_position = if nested_first { nested_extent } else { 500.0 };
        workspace.move_divider_to(&[], outer_position, extent);
        let inner_position = if nested_first { 500.0 } else { nested_extent };
        workspace.move_divider_to(&[!nested_first], inner_position, extent);
        assert_pane_widths(&workspace, extent, &[500.0, 350.0, 500.0]);
        (workspace, middle)
    }

    #[test]
    fn divider_movement_matches_in_both_three_column_tree_shapes() {
        let extent = THREE_COLUMN_EXTENT;
        let min = MIN_PANE_WIDTH;
        let max = extent - 2.0 * (min + DIVIDER_THICKNESS);
        let first = 500.0;
        let second = first + DIVIDER_THICKNESS + 350.0;
        let middle_room = 350.0 - min;
        for (boundary, distance, expected) in [
            (0, -20.0, [480.0, 370.0, 500.0]),
            (0, 20.0, [520.0, 330.0, 500.0]),
            (0, middle_room + 37.0, [537.0 + middle_room, min, 463.0]),
            (0, extent, [max, min, min]),
            (0, -extent, [min, 850.0 - min, 500.0]),
            (1, 20.0, [500.0, 370.0, 480.0]),
            (1, -20.0, [500.0, 330.0, 520.0]),
            (1, -middle_room - 37.0, [463.0, min, 537.0 + middle_room]),
            (1, -extent, [min, min, max]),
            (1, extent, [500.0, 850.0 - min, min]),
        ] {
            let (mut nested_first, _) = three_columns(true);
            let (mut nested_second, _) = three_columns(false);
            if boundary == 0 {
                assert!(nested_first.move_divider_to(&[false], first + distance, extent));
                assert!(nested_second.move_divider_to(&[], first + distance, extent));
            } else {
                assert!(nested_first.move_divider_to(&[], second + distance, extent));
                assert!(nested_second.move_divider_to(&[true], second + distance, extent));
            }
            assert_pane_widths(&nested_first, extent, &expected);
            assert_pane_widths(&nested_second, extent, &expected);
        }
    }

    #[test]
    fn pushing_an_ancestor_moves_the_shared_edge_of_perpendicular_branches() {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let left = workspace.focused().unwrap();
        let top = workspace
            .split(left, Axis::Horizontal, cwd.clone())
            .unwrap();
        let bottom = workspace.split(top, Axis::Vertical, cwd.clone()).unwrap();
        workspace.split(top, Axis::Horizontal, cwd.clone()).unwrap();
        workspace.split(bottom, Axis::Horizontal, cwd).unwrap();

        let extent = 1600.0;
        let before = pane_widths(&workspace, extent);
        let distance = before[1] - MIN_PANE_WIDTH + 60.0;
        let position = before[0] + DIVIDER_THICKNESS + before[1] - distance;
        assert!(workspace.move_divider_to(&[true, false], position, extent));
        assert_pane_widths(
            &workspace,
            extent,
            &[
                before[0] - 60.0,
                MIN_PANE_WIDTH,
                before[2] + distance,
                before[3] + 60.0,
                before[4],
            ],
        );
    }

    #[test]
    fn divider_pushes_multiple_ancestors_and_stops_at_the_last_minimum() {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let first = workspace.focused().unwrap();
        let second = workspace
            .split(first, Axis::Horizontal, cwd.clone())
            .unwrap();
        let third = workspace
            .split(second, Axis::Horizontal, cwd.clone())
            .unwrap();
        workspace.split(third, Axis::Horizontal, cwd).unwrap();
        let widths = [520.25, 397.125, 330.375, 480.5];
        let extent = widths.iter().sum::<f32>() + 3.0 * DIVIDER_THICKNESS;
        let second_position = widths[0] + DIVIDER_THICKNESS + widths[1];
        let third_position = second_position + DIVIDER_THICKNESS + widths[2];
        assert!(workspace.move_divider_to(&[], widths[0], extent));
        assert!(workspace.move_divider_to(&[true], second_position, extent));
        assert!(workspace.move_divider_to(&[true, true], third_position, extent));
        assert_pane_widths(&workspace, extent, &widths);

        let min = MIN_PANE_WIDTH;
        let distance = widths[1] + widths[2] - 2.0 * min + 71.875;
        assert!(workspace.move_divider_to(&[true, true], third_position - distance, extent));
        assert_pane_widths(
            &workspace,
            extent,
            &[widths[0] - 71.875, min, min, widths[3] + distance],
        );

        assert!(workspace.move_divider_to(&[true, true], 0.0, extent));
        assert_pane_widths(
            &workspace,
            extent,
            &[min, min, min, extent - 3.0 * (min + DIVIDER_THICKNESS)],
        );
        assert!(!workspace.move_divider_to(&[true, true], 0.0, extent));
    }

    #[test]
    fn reversing_a_nested_divider_drag_restores_ancestor_widths() {
        let (mut workspace, _) = three_columns(false);
        let extent = THREE_COLUMN_EXTENT;
        let before = pane_widths(&workspace, extent);
        let start = before[0] + before[1] + DIVIDER_THICKNESS * 1.5;
        let distance = 350.0 - MIN_PANE_WIDTH + 37.0;
        let mut drag = workspace
            .begin_divider_drag(vec![true], start, extent)
            .unwrap();
        assert_eq!(
            workspace.drag_divider_to(&mut drag, start - distance, extent),
            Some(true)
        );
        assert_pane_widths(
            &workspace,
            extent,
            &[463.0, MIN_PANE_WIDTH, 500.0 + distance],
        );
        assert_eq!(
            workspace.drag_divider_to(&mut drag, start - distance, extent),
            Some(false)
        );
        assert_eq!(
            workspace.drag_divider_to(&mut drag, start, extent),
            Some(true)
        );
        assert_eq!(pane_widths(&workspace, extent), before);
    }

    #[test]
    fn keyboard_divider_pushes_an_ancestor() {
        let (mut workspace, middle) = three_columns(false);
        let extent = THREE_COLUMN_EXTENT;
        let right = 850.0 + DIVIDER_THICKNESS;
        assert!(workspace.move_divider_to(
            &[true],
            500.0 + DIVIDER_THICKNESS + MIN_PANE_WIDTH,
            extent
        ));
        let before = pane_widths(&workspace, extent);
        assert!(
            workspace.move_divider(middle, Direction::Left, |path, axis| {
                assert_eq!((path, axis), (&[true][..], Axis::Horizontal));
                Some(extent)
            })
        );
        let step = right * 0.05;
        assert_pane_widths(
            &workspace,
            extent,
            &[before[0] - step, before[1], before[2] + step],
        );
    }

    #[test]
    fn reversing_a_divider_drag_restores_pane_widths_and_keeps_tab_changes() {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let left = workspace.focused().unwrap();
        let middle = workspace
            .split(left, Axis::Horizontal, cwd.clone())
            .unwrap();
        let right = workspace.split(middle, Axis::Horizontal, cwd).unwrap();
        let tab = workspace.pane(right).unwrap().active_tab().id();

        let extent = 1200.0;
        let before = pane_widths(&workspace, extent);
        let start = before[0] + DIVIDER_THICKNESS / 2.0;
        let mut drag = workspace.begin_divider_drag(vec![], start, extent).unwrap();
        assert_eq!(
            workspace.drag_divider_to(&mut drag, start + 80.0, extent),
            Some(true)
        );
        assert!(pane_widths(&workspace, extent)[2] < before[2]);
        assert_eq!(
            workspace.drag_divider_to(&mut drag, start + 80.0, extent),
            Some(false)
        );
        assert!(workspace.rename_tab(tab, "Renamed during drag"));

        assert_eq!(
            workspace.drag_divider_to(&mut drag, start, extent),
            Some(true)
        );
        assert_eq!(pane_widths(&workspace, extent), before);
        assert_eq!(
            workspace.pane(right).unwrap().active_tab().name.as_deref(),
            Some("Renamed during drag")
        );
    }

    #[test]
    fn nested_divider_drag_rejects_a_shape_change_outside_its_split() {
        let (mut workspace, _) = three_columns(false);
        let left = workspace.split_panes()[0].id();
        let extent = THREE_COLUMN_EXTENT;
        let start = 850.0 + DIVIDER_THICKNESS;
        let mut drag = workspace
            .begin_divider_drag(vec![true], start, extent)
            .unwrap();
        assert_eq!(
            workspace.drag_divider_to(&mut drag, start - 120.0, extent),
            Some(true)
        );
        workspace
            .split(left, Axis::Vertical, std::env::temp_dir())
            .unwrap();
        let after_split = pane_widths(&workspace, extent);

        assert_eq!(workspace.drag_divider_to(&mut drag, start, extent), None);
        assert_eq!(pane_widths(&workspace, extent), after_split);
    }

    #[test]
    fn divider_shrinks_the_nested_pane_with_room() {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let left = workspace.focused().unwrap();
        let middle = workspace
            .split(left, Axis::Horizontal, cwd.clone())
            .unwrap();
        workspace.split(middle, Axis::Horizontal, cwd).unwrap();

        let extent = 1200.0;
        let right = extent / 2.0 - DIVIDER_THICKNESS;
        assert!(workspace.move_divider_to(
            &[true],
            600.0 + DIVIDER_THICKNESS + MIN_PANE_WIDTH,
            extent
        ));
        let last = right - MIN_PANE_WIDTH - DIVIDER_THICKNESS;
        assert_eq!(
            pane_widths(&workspace, extent),
            [600.0, MIN_PANE_WIDTH, last]
        );

        assert!(workspace.move_divider_to(&[], 610.0, extent));
        assert_eq!(
            pane_widths(&workspace, extent),
            [610.0, MIN_PANE_WIDTH, last - 10.0]
        );

        assert!(workspace.move_divider_to(&[], 900.0, extent));
        let limit = extent - 2.0 * (DIVIDER_THICKNESS + MIN_PANE_WIDTH);
        assert_eq!(
            pane_widths(&workspace, extent),
            [limit, MIN_PANE_WIDTH, MIN_PANE_WIDTH]
        );
        assert!(!workspace.move_divider_to(&[], 910.0, extent));
    }

    #[test]
    fn drag_and_keyboard_keep_a_deeply_nested_pane_at_its_minimum() {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let left = workspace.focused().unwrap();
        let second = workspace
            .split(left, Axis::Horizontal, cwd.clone())
            .unwrap();
        let third = workspace
            .split(second, Axis::Horizontal, cwd.clone())
            .unwrap();
        workspace.split(third, Axis::Horizontal, cwd).unwrap();

        let extent = 2400.0;
        let right_start = extent / 2.0 + DIVIDER_THICKNESS;
        assert!(workspace.move_divider_to(&[true], right_start + 480.0, extent));
        let inner_start = right_start + 480.0 + DIVIDER_THICKNESS;
        assert!(workspace.move_divider_to(&[true, true], inner_start + MIN_PANE_WIDTH, extent));
        let before = pane_widths(&workspace, extent);
        assert_eq!(before[2], MIN_PANE_WIDTH);

        assert!(workspace.move_divider_to(&[], 1230.0, extent));
        let dragged = pane_widths(&workspace, extent);
        assert_eq!(dragged[0], 1230.0);
        assert!((dragged[1] - (before[1] - 30.0)).abs() < 0.001);
        assert_eq!(dragged[2], MIN_PANE_WIDTH);
        assert!((dragged[3] - before[3]).abs() < 0.001);
        assert!(dragged.iter().all(|width| *width >= MIN_PANE_WIDTH));

        assert!(
            workspace.move_divider(left, Direction::Right, |path, axis| {
                assert_eq!((path, axis), (&[][..], Axis::Horizontal));
                Some(extent)
            })
        );
        let moved = pane_widths(&workspace, extent);
        assert!(moved[0] > dragged[0]);
        assert!((moved[1] - (dragged[1] - 120.0)).abs() < 0.001);
        assert_eq!(moved[2], MIN_PANE_WIDTH);
        assert!((moved[3] - dragged[3]).abs() < 0.001);
        assert!(moved.iter().all(|width| *width >= MIN_PANE_WIDTH));
    }

    #[test]
    fn drag_and_keyboard_shrink_both_branches_of_a_perpendicular_split() {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let left = workspace.focused().unwrap();
        let top = workspace
            .split(left, Axis::Horizontal, cwd.clone())
            .unwrap();
        let bottom = workspace.split(top, Axis::Vertical, cwd.clone()).unwrap();
        workspace.split(top, Axis::Horizontal, cwd.clone()).unwrap();
        workspace.split(bottom, Axis::Horizontal, cwd).unwrap();

        let extent = 1600.0;
        let right = extent / 2.0 - DIVIDER_THICKNESS;
        let right_start = extent / 2.0 + DIVIDER_THICKNESS;
        assert!(workspace.move_divider_to(
            &[true, false],
            right_start + MIN_PANE_WIDTH + 10.0,
            extent
        ));
        assert!(workspace.move_divider_to(&[true, true], extent, extent));
        let wide = right - DIVIDER_THICKNESS - MIN_PANE_WIDTH;
        assert_eq!(
            pane_widths(&workspace, extent),
            [
                800.0,
                MIN_PANE_WIDTH + 10.0,
                wide - 10.0,
                wide,
                MIN_PANE_WIDTH
            ]
        );

        assert!(workspace.move_divider_to(&[], 820.0, extent));
        assert_pane_widths(
            &workspace,
            extent,
            &[
                820.0,
                MIN_PANE_WIDTH,
                wide - 20.0,
                wide - 20.0,
                MIN_PANE_WIDTH,
            ],
        );

        assert!(
            workspace.move_divider(left, Direction::Right, |path, axis| {
                assert_eq!((path, axis), (&[][..], Axis::Horizontal));
                Some(extent)
            })
        );
        let moved = pane_widths(&workspace, extent);
        assert!((moved[0] - 900.0).abs() < 0.001);
        assert!(moved[1] < MIN_PANE_WIDTH + 0.001);
        assert!(moved[4] < MIN_PANE_WIDTH + 0.001);
        assert!((moved[2] - (wide - 100.0)).abs() < 0.001);
        assert!((moved[3] - (wide - 100.0)).abs() < 0.001);
        assert!(moved.iter().all(|width| *width >= MIN_PANE_WIDTH));
    }

    #[test]
    fn divider_keeps_the_far_panes_unchanged_in_both_directions() {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let left = workspace.focused().unwrap();
        let right = workspace
            .split(left, Axis::Horizontal, cwd.clone())
            .unwrap();
        workspace
            .split(left, Axis::Horizontal, cwd.clone())
            .unwrap();
        workspace.split(right, Axis::Horizontal, cwd).unwrap();

        let extent = 4000.0;
        assert!(workspace.move_divider_to(&[false], 1400.0, extent));
        assert!(workspace.move_divider_to(
            &[true],
            extent / 2.0 + DIVIDER_THICKNESS + 900.0,
            extent
        ));
        let last = 2000.0 - 900.0 - 2.0 * DIVIDER_THICKNESS;

        assert!(workspace.move_divider_to(&[], 2450.0, extent));
        assert_pane_widths(
            &workspace,
            extent,
            &[1400.0, 1050.0 - DIVIDER_THICKNESS, 450.0, last],
        );

        assert!(workspace.move_divider_to(&[], 1800.0, extent));
        assert_pane_widths(
            &workspace,
            extent,
            &[1400.0, 400.0 - DIVIDER_THICKNESS, 1100.0, last],
        );
        let right_first = 1100.0 * (4400.0 - DIVIDER_THICKNESS) / (2200.0 - DIVIDER_THICKNESS);
        assert_pane_widths(
            &workspace,
            extent * 2.0,
            &[
                2800.0,
                800.0 - DIVIDER_THICKNESS,
                right_first,
                4400.0 - right_first - 2.0 * DIVIDER_THICKNESS,
            ],
        );
    }

    #[test]
    fn divider_shrinks_three_panes_in_order_from_the_boundary() {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let first = workspace.focused().unwrap();
        let second = workspace
            .split(first, Axis::Horizontal, cwd.clone())
            .unwrap();
        let third = workspace
            .split(second, Axis::Horizontal, cwd.clone())
            .unwrap();
        workspace.split(third, Axis::Horizontal, cwd).unwrap();

        let extent = 3200.0;
        let before = pane_widths(&workspace, extent);
        let first_room = before[1] - MIN_PANE_WIDTH;
        let second_room = before[2] - MIN_PANE_WIDTH;
        for (distance, second, third, fourth) in [
            (20.0, before[1] - 20.0, before[2], before[3]),
            (
                first_room + 20.0,
                MIN_PANE_WIDTH,
                before[2] - 20.0,
                before[3],
            ),
            (
                first_room + second_room + 20.0,
                MIN_PANE_WIDTH,
                MIN_PANE_WIDTH,
                before[3] - 20.0,
            ),
        ] {
            assert!(workspace.move_divider_to(&[], before[0] + distance, extent));
            assert_pane_widths(
                &workspace,
                extent,
                &[before[0] + distance, second, third, fourth],
            );
        }
    }

    #[test]
    fn nested_divider_moves_to_the_minimum_without_moving_the_outer_divider() {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let first = workspace.focused().unwrap();
        workspace
            .split(first, Axis::Horizontal, cwd.clone())
            .unwrap();
        workspace.split(first, Axis::Horizontal, cwd).unwrap();

        let extent = 16000.0;
        assert!(workspace.move_divider_to(&[false], 400.0, extent));
        assert!(workspace.move_divider_to(&[], 8400.0, extent));
        assert_pane_widths(
            &workspace,
            extent,
            &[
                400.0,
                8000.0 - DIVIDER_THICKNESS,
                7600.0 - DIVIDER_THICKNESS,
            ],
        );
        assert!(workspace.move_divider_to(&[false], 350.0, extent));
        assert_pane_widths(
            &workspace,
            extent,
            &[
                350.0,
                8050.0 - DIVIDER_THICKNESS,
                7600.0 - DIVIDER_THICKNESS,
            ],
        );
        assert!(workspace.move_divider_to(&[false], 0.0, extent));
        assert_pane_widths(
            &workspace,
            extent,
            &[
                MIN_PANE_WIDTH,
                8400.0 - MIN_PANE_WIDTH - DIVIDER_THICKNESS,
                7600.0 - DIVIDER_THICKNESS,
            ],
        );
        assert!(!workspace.move_divider_to(&[false], 0.0, extent));
    }

    #[test]
    fn keyboard_divider_keeps_the_far_pane_unchanged() {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let first = workspace.focused().unwrap();
        let second = workspace
            .split(first, Axis::Horizontal, cwd.clone())
            .unwrap();
        workspace.split(first, Axis::Horizontal, cwd).unwrap();

        let extent = 2000.0;
        let before = pane_widths(&workspace, extent);
        assert!(
            workspace.move_divider(second, Direction::Right, |path, axis| {
                assert_eq!((path, axis), (&[][..], Axis::Horizontal));
                Some(extent)
            })
        );
        assert_pane_widths(
            &workspace,
            extent,
            &[before[0], before[1] + 100.0, before[2] - 100.0],
        );
    }

    #[test]
    fn divider_can_shrink_all_nested_panes_to_the_minimum() {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let left = workspace.focused().unwrap();
        let first_right = workspace
            .split(left, Axis::Horizontal, cwd.clone())
            .unwrap();
        let last_right = workspace
            .split(first_right, Axis::Horizontal, cwd.clone())
            .unwrap();
        let mut columns = vec![last_right];
        for _ in 0..5 {
            let new_columns: Vec<_> = columns
                .iter()
                .map(|pane| {
                    workspace
                        .split(*pane, Axis::Horizontal, cwd.clone())
                        .unwrap()
                })
                .collect();
            columns.extend(new_columns);
        }

        let extent = 40000.0;
        let right_start = extent / 2.0 + DIVIDER_THICKNESS;
        assert!(workspace.move_divider_to(&[true], right_start + 2.0 * MIN_PANE_WIDTH, extent));
        assert!(workspace.move_divider_to(&[], extent, extent));
        let widths = pane_widths(&workspace, extent);
        assert!(
            widths[1..]
                .iter()
                .all(|width| (MIN_PANE_WIDTH..MIN_PANE_WIDTH + 0.01).contains(width)),
            "{widths:?}"
        );
        assert!(!workspace.move_divider_to(&[], extent, extent));
        let restored =
            super::super::persistence::decode(&serde_json::to_vec(&workspace).unwrap()).unwrap();
        assert_eq!(pane_widths(&restored, extent), widths);
    }

    #[test]
    fn nested_vertical_divider_stops_at_the_minimum_pane_height() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let first = workspace.focused().unwrap();
        let second = workspace
            .split(first, Axis::Horizontal, "/tmp/a".into())
            .unwrap();
        workspace
            .split(second, Axis::Vertical, "/tmp/a".into())
            .unwrap();
        let extent = 10000.0;
        assert!(workspace.move_divider_to(&[true], extent, extent));
        let Some(Node::Split(split)) = workspace.root() else {
            panic!()
        };
        assert_eq!(split.ratio(), 0.5);
        let Node::Split(split) = split.second() else {
            panic!()
        };
        let bottom_height = extent - extent * split.ratio() - DIVIDER_THICKNESS;
        assert!((MIN_PANE_HEIGHT..MIN_PANE_HEIGHT + 0.001).contains(&bottom_height));
        assert!(!workspace.move_divider_to(&[true], extent, extent));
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
    fn divider_leaves_room_for_both_panes_in_a_nested_split() {
        let mut workspace = Workspace::new("/tmp/a".into());
        let first = workspace.focused().unwrap();
        workspace
            .split(first, Axis::Horizontal, "/tmp/b".into())
            .unwrap();
        workspace
            .split(first, Axis::Horizontal, "/tmp/c".into())
            .unwrap();
        assert!(workspace.move_divider_to(&[false], 1500.0, 4000.0));

        assert!(workspace.move_divider_to(&[], 50.0, 4000.0));
        let first = 2.0 * MIN_PANE_WIDTH + DIVIDER_THICKNESS;
        assert_eq!(
            pane_widths(&workspace, 4000.0),
            [
                MIN_PANE_WIDTH,
                MIN_PANE_WIDTH,
                4000.0 - first - DIVIDER_THICKNESS
            ]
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
        let first = 2.0 * MIN_PANE_WIDTH + DIVIDER_THICKNESS;
        assert_eq!(
            pane_widths(&workspace, 2400.0),
            [
                MIN_PANE_WIDTH,
                MIN_PANE_WIDTH,
                first,
                2400.0 - first - DIVIDER_THICKNESS
            ]
        );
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
    fn divider_never_shrinks_a_far_pane_already_below_the_minimum() {
        let cwd = std::env::temp_dir();
        let mut workspace = Workspace::new(cwd.clone());
        let left = workspace.focused().unwrap();
        let right = workspace
            .split(left, Axis::Horizontal, cwd.clone())
            .unwrap();
        workspace.split(right, Axis::Horizontal, cwd).unwrap();

        let extent = 1000.0;
        assert!(!workspace.move_divider_to(&[], 520.0, extent));
        assert!(workspace.move_divider_to(&[], 470.0, extent));
        assert_eq!(pane_widths(&workspace, extent), [470.0, 278.0, 244.0]);

        assert!(workspace.move_divider_to(&[], 520.0, extent));
        let limit = extent - MIN_PANE_WIDTH - 244.0 - 2.0 * DIVIDER_THICKNESS;
        assert_eq!(
            pane_widths(&workspace, extent),
            [limit, MIN_PANE_WIDTH, 244.0]
        );
        assert!(!workspace.move_divider_to(&[], 520.0, extent));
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
        assert!(workspace.move_divider_to(&[true], 9600.0, extent));
        let width = 2.0 * (extent + DIVIDER_THICKNESS);
        let inner_position = width - DIVIDER_THICKNESS - 400.0;
        assert!(workspace.move_divider_to(&[true, true], inner_position, width));
        let split_extent = |path: &[bool], axis| match (path, axis) {
            ([true], Axis::Vertical) => Some(extent),
            ([true, true], Axis::Horizontal) => Some(width),
            _ => None,
        };

        assert!(!workspace.move_divider(left, Direction::Down, split_extent));
        let before = pane_widths(&workspace, width);
        assert!(workspace.move_divider(far_right, Direction::Left, split_extent));
        assert_pane_widths(
            &workspace,
            width,
            &[before[0], before[1], before[2] - 500.0, before[3] + 500.0],
        );
        assert!(workspace.move_divider(far_right, Direction::Right, split_extent));
        assert!(workspace.move_divider(far_right, Direction::Right, split_extent));
        assert!(!workspace.move_divider(far_right, Direction::Right, split_extent));
        assert_pane_widths(
            &workspace,
            width,
            &[
                before[0],
                before[1],
                extent - DIVIDER_THICKNESS - MIN_PANE_WIDTH,
                MIN_PANE_WIDTH,
            ],
        );

        assert!(workspace.move_divider(far_right, Direction::Up, split_extent));
        assert!((workspace.pane_rectangles()[1].1.bottom - 0.91).abs() < 1e-7);
        assert!(workspace.move_divider(far_right, Direction::Down, split_extent));
        assert!(workspace.move_divider(far_right, Direction::Down, split_extent));
        assert!(!workspace.move_divider(far_right, Direction::Down, split_extent));
        let top_ratio = workspace.pane_rectangles()[1].1.bottom as f32;
        let bottom_height = extent - extent * top_ratio - DIVIDER_THICKNESS;
        assert!((MIN_PANE_HEIGHT..MIN_PANE_HEIGHT + 0.001).contains(&bottom_height));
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
