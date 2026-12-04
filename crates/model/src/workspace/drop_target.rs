use super::{
    Workspace,
    split::Direction,
    tabs::{PaneId, TabDestination, TabId, TabIndex},
};
use crate::geometry::{Point, Rect};

#[derive(Clone, Copy)]
pub enum TabBarDrop {
    Before(TabId),
    End(PaneId),
}

impl TabBarDrop {
    pub fn destination(self, workspace: &Workspace) -> Option<TabDestination> {
        let (pane, index) = match self {
            Self::Before(tab) => {
                let (pane, index) = workspace.tab_location(tab)?;
                (pane, TabIndex::At(index))
            }
            Self::End(pane) => (pane, TabIndex::Last),
        };
        Some(TabDestination::InPane(pane, index))
    }
}

pub fn pane_drop_side(bounds: Rect, position: Point, floating: bool) -> Option<Direction> {
    if floating {
        return None;
    }
    let x = (position.x - bounds.origin.x) / bounds.size.width;
    let y = (position.y - bounds.origin.y) / bounds.size.height;
    [
        (x, Direction::Left),
        (1.0 - x, Direction::Right),
        (y, Direction::Up),
        (1.0 - y, Direction::Down),
    ]
    .into_iter()
    .filter(|(distance, _)| *distance <= 0.25)
    .min_by(|(a, _), (b, _)| a.total_cmp(b))
    .map(|(_, direction)| direction)
}

pub fn pane_drop_destination(
    workspace: &Workspace,
    tab: TabId,
    pane: PaneId,
    side: Option<Direction>,
) -> Option<TabDestination> {
    if let Some(side) = side.filter(|_| !workspace.is_floating(pane)) {
        Some(TabDestination::Beside(pane, side))
    } else {
        let (source, _) = workspace.tab_location(tab)?;
        (source != pane).then_some(TabDestination::InPane(pane, TabIndex::Last))
    }
}
