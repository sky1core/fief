use super::TerminalPane;
use crate::{platform, widgets::home_dir};
use fief_external::terminal_input::CellPosition;
use fief_model::{
    screen::{LinkHit, LinkSpan, PathCandidates, Screen, ScreenLink},
    terminal_input::{LinkTarget, cell_position, link_hover_enabled},
};
use gpui::{Context, Pixels, Point, Task, Window, point};
use std::{
    ops::RangeInclusive,
    sync::{Arc, Weak},
};

#[derive(Default)]
pub(super) struct LinkInteraction {
    cell: Option<CellPosition>,
    checked: Option<(CellPosition, RangeInclusive<u16>)>,
    command: bool,
    enabled: bool,
    hover: Option<HoverLink>,
    pub(super) press: Option<LinkPress>,
    pub(super) menu_lookup: Option<MenuLookup>,
}

pub(super) struct LinkPress {
    pub(super) position: Point<Pixels>,
    pub(super) rows: RangeInclusive<u16>,
    cell: CellPosition,
    target: ScreenLink,
    updated_paths: Option<Arc<PathCandidates>>,
}

pub(super) struct MenuLookup {
    pub(super) rows: RangeInclusive<u16>,
    cell: CellPosition,
    candidates: Arc<PathCandidates>,
    _lookup: LinkLookup,
}

impl LinkPress {
    pub(super) fn recheck(&mut self, screen: &Screen) -> bool {
        let LinkHit { target, rows } = screen.link_at(self.cell.row, self.cell.col);
        self.rows = rows;
        match (&self.target, target) {
            (ScreenLink::Paths(original), Some(ScreenLink::Paths(current))) => {
                self.updated_paths = (&current != original).then(|| Arc::new(current));
                true
            }
            (_, current) => current.as_ref() == Some(&self.target),
        }
    }
}

impl MenuLookup {
    pub(super) fn recheck(&mut self, screen: &Screen) -> bool {
        let LinkHit { target, rows } = screen.link_at(self.cell.row, self.cell.col);
        self.rows = rows;
        let Some(ScreenLink::Paths(candidates)) = target else {
            return false;
        };
        if &candidates != self.candidates.as_ref() {
            self.candidates = Arc::new(candidates);
        }
        true
    }
}

enum HoverLink {
    Url(Vec<LinkSpan>),
    Path {
        candidates: Arc<PathCandidates>,
        spans: Vec<LinkSpan>,
        _lookup: LinkLookup,
    },
}

struct LinkLookup {
    _lifetime: Arc<()>,
    _task: Task<()>,
}

impl LinkLookup {
    fn new(spawn: impl FnOnce(Weak<()>) -> Task<()>) -> Self {
        let lifetime = Arc::new(());
        let task = spawn(Arc::downgrade(&lifetime));
        Self {
            _lifetime: lifetime,
            _task: task,
        }
    }
}

impl LinkInteraction {
    pub(super) fn checked_rows(&self) -> Option<&RangeInclusive<u16>> {
        self.checked.as_ref().map(|(_, rows)| rows)
    }

    pub(super) fn spans(&self) -> &[LinkSpan] {
        if self.enabled {
            match &self.hover {
                Some(HoverLink::Url(spans) | HoverLink::Path { spans, .. }) => return spans,
                None => {}
            }
        }
        &[]
    }
}

impl TerminalPane {
    pub(super) fn link_cell_at(&self, position: Point<Pixels>) -> Option<CellPosition> {
        if self.covered_by_floating(position) {
            return None;
        }
        self.view_point(position, true).map(cell_position)
    }

    pub(super) fn clear_link_hover(&mut self, cx: &mut Context<Self>) {
        let was_visible = !self.links.spans().is_empty();
        self.links.cell = None;
        self.links.checked = None;
        self.links.hover = None;
        if was_visible {
            cx.notify();
        }
    }

    pub(crate) fn link_modifiers_changed(&mut self, command: bool, cx: &mut Context<Self>) {
        self.update_link_hover(self.links.cell, command, cx);
    }

    pub(super) fn refresh_link_mode(&mut self, cx: &mut Context<Self>) {
        self.link_modifiers_changed(self.links.command, cx);
    }

    pub(super) fn recheck_link_hover(&mut self, cwd_changed: bool, cx: &mut Context<Self>) {
        self.links.checked = None;
        if cwd_changed && matches!(self.links.hover, Some(HoverLink::Path { .. })) {
            let was_visible = !self.links.spans().is_empty();
            self.links.hover = None;
            if was_visible {
                cx.notify();
            }
        }
        self.refresh_link_mode(cx);
    }

    pub(super) fn move_link_pointer(
        &mut self,
        cell: Option<CellPosition>,
        command: bool,
        cx: &mut Context<Self>,
    ) {
        if self.links.cell != cell || self.links.command != command {
            self.update_link_hover(cell, command, cx);
        }
    }

    fn update_link_hover(
        &mut self,
        cell: Option<CellPosition>,
        command: bool,
        cx: &mut Context<Self>,
    ) {
        let cell_changed = self.links.cell != cell;
        self.links.command = command;
        self.links.cell = cell;
        let enabled = link_hover_enabled(self.screen.mode, command, self.agent_program.is_some());
        if self.links.enabled != enabled {
            self.links.enabled = enabled;
            if self.links.hover.is_some() {
                cx.notify();
            }
        }
        let Some(cell) = cell else {
            self.clear_link_hover(cx);
            return;
        };
        if !enabled {
            if cell_changed {
                self.links.checked = None;
                self.links.hover = None;
            }
            return;
        }
        if self
            .links
            .checked
            .as_ref()
            .is_some_and(|(checked, _)| *checked == cell)
        {
            return;
        }
        let LinkHit { target, rows } = self.screen.link_at(cell.row, cell.col);
        self.links.checked = Some((cell, rows));
        if let (Some(ScreenLink::Paths(candidate)), Some(HoverLink::Path { candidates, .. })) =
            (&target, &self.links.hover)
            && candidate == candidates.as_ref()
        {
            return;
        }
        let was_visible = !self.links.spans().is_empty();
        self.links.hover = match target {
            Some(ScreenLink::Url { spans, .. }) => Some(HoverLink::Url(spans)),
            Some(ScreenLink::Paths(candidates)) => {
                let candidates = Arc::new(candidates);
                let lookup_candidates = candidates.clone();
                let cwd = self.screen.cwd().map(ToOwned::to_owned);
                let home = home_dir(cx).to_owned();
                let executor = cx.background_executor().clone();
                let lookup = LinkLookup::new(|active| {
                    cx.spawn(async move |pane, cx| {
                        let spans = executor
                            .spawn(async move {
                                platform::resolve_link_path(
                                    &lookup_candidates,
                                    cwd.as_deref(),
                                    &home,
                                    || active.strong_count() != 0,
                                )
                                .map(|(candidate, _)| candidate.spans)
                            })
                            .await;
                        if let Some(found) = spans {
                            let _ = pane.update(cx, |pane, cx| {
                                if let Some(HoverLink::Path { spans, .. }) = &mut pane.links.hover {
                                    *spans = found;
                                    if pane.links.enabled {
                                        cx.notify();
                                    }
                                }
                            });
                        }
                    })
                });
                Some(HoverLink::Path {
                    candidates,
                    spans: Vec::new(),
                    _lookup: lookup,
                })
            }
            None => None,
        };
        if was_visible || !self.links.spans().is_empty() {
            cx.notify();
        }
    }

    pub(super) fn open_terminal_link(&self, cell: CellPosition, cx: &Context<Self>) {
        match self.screen.link_at(cell.row, cell.col).target {
            Some(ScreenLink::Url { url, .. }) => cx.open_url(&url),
            #[cfg(target_os = "macos")]
            Some(ScreenLink::Paths(candidates)) => {
                platform::open_link_path(candidates, self.screen.cwd().map(ToOwned::to_owned), cx);
            }
            _ => {}
        }
    }

    pub(super) fn record_link_press(&mut self, position: Point<Pixels>) {
        self.links.press = self
            .mouse
            .link_click_cell()
            .filter(|cell| self.link_cell_at(position) == Some(*cell))
            .and_then(|cell| {
                let LinkHit { target, rows } = self.screen.link_at(cell.row, cell.col);
                target.map(|target| LinkPress {
                    position,
                    rows,
                    cell,
                    target,
                    updated_paths: None,
                })
            });
    }

    pub(super) fn request_link_menu(
        &mut self,
        cell: CellPosition,
        press: LinkPress,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(bounds), Some(metrics)) = (self.bounds, self.metrics) else {
            return;
        };
        let row_height = metrics.cell_height;
        let row_top = point(
            press.position.x,
            bounds.top() + row_height * f32::from(cell.row),
        );
        match press.target {
            ScreenLink::Url { url, .. } => {
                cx.emit(super::PaneEvent::LinkMenu {
                    target: LinkTarget::Url(url),
                    row_top,
                    row_height,
                });
            }
            ScreenLink::Paths(candidates) => {
                let original = Arc::new(candidates);
                let candidates = press.updated_paths.unwrap_or_else(|| original.clone());
                let cwd = self.screen.cwd().map(ToOwned::to_owned);
                let home = home_dir(cx).to_owned();
                let executor = cx.background_executor().clone();
                let lookup = LinkLookup::new(|active| {
                    cx.spawn_in(window, async move |pane, cx| {
                        let resolve = |candidates: Arc<PathCandidates>| {
                            let (cwd, home, active) = (cwd.clone(), home.clone(), active.clone());
                            executor.spawn(async move {
                                platform::resolve_link_path(
                                    &candidates,
                                    cwd.as_deref(),
                                    &home,
                                    || active.strong_count() != 0,
                                )
                                .map(|(candidate, _)| candidate)
                            })
                        };
                        let mut checked = original;
                        let found = resolve(checked.clone()).await;
                        let mut unchanged = found.is_some();
                        loop {
                            let Ok(Some(next)) = pane.update_in(cx, |pane, window, cx| {
                                let current = &pane.links.menu_lookup.as_ref()?.candidates;
                                if unchanged
                                    && pane.focus.is_focused(window)
                                    && let Some(found) = &found
                                {
                                    if checked != *current {
                                        return Some(current.clone());
                                    }
                                    cx.emit(super::PaneEvent::LinkMenu {
                                        target: LinkTarget::Path(found.path.clone()),
                                        row_top,
                                        row_height,
                                    });
                                }
                                pane.links.menu_lookup = None;
                                None
                            }) else {
                                break;
                            };
                            checked = next;
                            unchanged = resolve(checked.clone()).await == found;
                        }
                    })
                });
                self.links.menu_lookup = Some(MenuLookup {
                    rows: press.rows,
                    cell,
                    candidates,
                    _lookup: lookup,
                });
            }
        }
    }
}
