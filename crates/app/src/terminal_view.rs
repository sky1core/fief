mod links;
mod paint;
mod pending_input;

use super::{
    appearance::theme, client::HostChannel, geometry::FloatingOcclusion, input,
    preferences::SettingsGlobal, settings::terminal_font_family,
};
use crate::theme::hsla;
use fief_core::protocol::TerminalMode;
use fief_core::protocol::{
    AgentProgram, ClientMessage, GridSize, ScrollRequest, SelectAction, SessionId, ViewPoint,
};
use fief_external::terminal_input::{self as encoding, CellPosition};
use fief_model::{
    screen::Screen,
    terminal_input::{
        self, ClipboardPaste, KeyInput, KeyText, KeyboardState, LinkTarget, MarkedText, MousePress,
        MouseState, PendingCompositionCommit, SelectionMotion, TextReplacement, WheelDecision,
    },
    text_editing::utf16_to_byte,
    workspace::tabs::{Tab, TabState},
};
use gpui::prelude::FluentBuilder;
use gpui::{
    App, Bounds, ClipboardEntry, Context, DispatchPhase, ElementInputHandler, EntityInputHandler,
    EventEmitter, FocusHandle, Focusable, HoverListenerMode, InteractiveElement, IntoElement,
    KeyDownEvent, KeyUpEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Pixels, Point, Render, ScrollEvent, SharedString, Size,
    StatefulInteractiveElement, Styled, Task, UTF16Selection, Window, canvas, div, font, point, px,
    size,
};
use links::LinkInteraction;
use paint::{PaintPlan, RowPaintCache};
use pending_input::PendingInput;
use std::{ops::Range, path::PathBuf, rc::Rc, time::Duration};

const HORIZONTAL_PADDING: Pixels = px(6.0);
const VERTICAL_PADDING: Pixels = px(4.0);

#[derive(Clone, Copy, Debug, PartialEq)]
struct Metrics {
    font_size: Pixels,
    cell_width: Pixels,
    cell_height: Pixels,
}

impl Metrics {
    fn measure(font_family: &SharedString, font_size: f32, window: &Window) -> Self {
        let text = window.text_system();
        let font_size = px(font_size);
        let id = text.resolve_font(&font(font_family.clone()));
        let cell_width = text.layout_width(id, font_size, 'm');
        let ascent = text.ascent(id, font_size);
        let descent = text.descent(id, font_size);
        let cell_height = px((f32::from(ascent) + f32::from(descent).abs()).ceil());
        Self {
            font_size,
            cell_width,
            cell_height,
        }
    }

    fn grid(&self, area: Size<Pixels>) -> GridSize {
        let cols = (f32::from(area.width) / f32::from(self.cell_width))
            .floor()
            .clamp(2.0, 1000.0);
        let rows = (f32::from(area.height) / f32::from(self.cell_height))
            .floor()
            .clamp(1.0, 1000.0);
        GridSize {
            cols: cols as u16,
            rows: rows as u16,
            cell_width: f32::from(self.cell_width).round() as u16,
            cell_height: f32::from(self.cell_height).round() as u16,
        }
    }
}

#[derive(PartialEq)]
pub(crate) enum Content {
    Empty,
    Starting(SessionId),
    Session(SessionId),
}

impl Content {
    pub(crate) fn for_tab(tab: &Tab) -> Self {
        match tab.state {
            TabState::Waiting | TabState::Creating => Self::Starting(tab.session.clone()),
            TabState::Live => Self::Session(tab.session.clone()),
            TabState::Failed(_) => Self::Empty,
        }
    }

    pub(crate) fn session(&self) -> Option<&SessionId> {
        match self {
            Self::Session(session) => Some(session),
            Self::Empty | Self::Starting(_) => None,
        }
    }
}

enum FrameSubscription {
    Inactive,
    Paused,
    Active { size: GridSize, snapshot: Snapshot },
}

enum Snapshot {
    AwaitingAttach(u64),
    WaitingFull,
    Receiving,
    Complete,
}

pub(crate) enum PaneEvent {
    Focused,
    GridMeasured,
    LinkMenu {
        target: LinkTarget,
        row_top: Point<Pixels>,
        row_height: Pixels,
    },
}

const AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(50);

struct Autoscroll {
    position: Point<Pixels>,
    ticks: Option<Task<()>>,
}

pub(crate) struct TerminalPane {
    shared: Rc<HostChannel>,
    focus: FocusHandle,
    content: Content,
    visible: bool,
    agent_program: Option<AgentProgram>,
    screen: Screen,
    row_paint: RowPaintCache,
    subscription: FrameSubscription,
    pause_request: Option<u64>,
    grid_size: Option<GridSize>,
    pending_input: Vec<PendingInput>,
    composition_waits_for_mode: bool,
    selection_cleared_on_replay: Option<bool>,
    terminal_font_family: SharedString,
    font_size: f32,
    metrics: Option<Metrics>,
    marked_text: MarkedText,
    awaiting_key_text: Option<String>,
    mouse: MouseState,
    links: LinkInteraction,
    autoscroll: Option<Autoscroll>,
    bounds: Option<Bounds<Pixels>>,
    occluding_bounds: Option<FloatingOcclusion>,
    bottom_radius: Pixels,
    keyboard: KeyboardState,
    _subscriptions: Vec<gpui::Subscription>,
}

impl EventEmitter<PaneEvent> for TerminalPane {}

impl Focusable for TerminalPane {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TerminalPane {
    pub(crate) fn new(
        shared: Rc<HostChannel>,
        content: Content,
        font_size: f32,
        occluding_bounds: Option<FloatingOcclusion>,
        bottom_radius: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let terminal_focus = focus.clone();
        let pane = cx.weak_entity();
        let subscriptions = vec![
            cx.on_focus(&focus, window, |this, _, cx| {
                this.report_focus(true);
                cx.emit(PaneEvent::Focused);
                cx.notify();
            }),
            cx.on_blur(&focus, window, |this, _, cx| {
                this.report_focus(false);
                cx.notify();
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if !window.is_window_active() {
                    this.end_drag();
                    this.clear_link_hover(cx);
                    this.links.menu_lookup = None;
                }
                if this.focus.is_focused(window) {
                    cx.notify();
                }
            }),
            cx.intercept_keystrokes(move |event, window, cx| {
                if !event.keystroke.is_modifier_key()
                    && terminal_focus.is_focused(window)
                    && let Some(pane) = pane.upgrade()
                {
                    pane.update(cx, |pane, _| pane.cancel_pending_link_menu());
                }
            }),
        ];
        Self {
            shared,
            focus,
            content,
            visible: window.is_visible(),
            agent_program: None,
            screen: Screen::default(),
            row_paint: RowPaintCache::default(),
            subscription: FrameSubscription::Inactive,
            pause_request: None,
            grid_size: None,
            pending_input: Vec::new(),
            composition_waits_for_mode: false,
            selection_cleared_on_replay: None,
            terminal_font_family: terminal_font_family(
                &cx.global::<SettingsGlobal>().0,
                cx.text_system(),
            )
            .to_owned()
            .into(),
            font_size,
            metrics: None,
            marked_text: MarkedText::default(),
            awaiting_key_text: None,
            mouse: MouseState::default(),
            links: LinkInteraction::default(),
            keyboard: KeyboardState::default(),
            autoscroll: None,
            bounds: None,
            occluding_bounds,
            bottom_radius,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn grid_size(&self) -> Option<GridSize> {
        self.grid_size
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.visible
    }

    pub(crate) fn set_visible(&mut self, visible: bool, window: &Window, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if visible {
            // The pane may have changed size while it was outside the rendered layout.
            // Attach only after measuring its current bounds, requesting a fresh full frame.
            self.grid_size = None;
            cx.notify();
        } else {
            if self.focus.is_focused(window) {
                self.report_focus(false);
            }
            self.sync_attachment(window);
            self.end_drag();
            self.clear_link_hover(cx);
            self.links.menu_lookup = None;
        }
    }

    pub(crate) fn invalidate_grid_size(&mut self, cx: &mut Context<Self>) {
        self.grid_size = None;
        cx.notify();
    }

    fn session(&self) -> Option<&SessionId> {
        self.content.session()
    }

    pub(super) fn input_target(&self) -> Option<&SessionId> {
        if !self.visible || !self.shared.sessions_listed() {
            return None;
        }
        match &self.content {
            Content::Starting(session) | Content::Session(session) => Some(session),
            Content::Empty => None,
        }
    }

    fn input_session(&self) -> Option<&SessionId> {
        match self.subscription {
            FrameSubscription::Active {
                snapshot: Snapshot::Complete,
                ..
            } => self.session(),
            _ => None,
        }
    }

    fn waiting_for_input_screen(&self) -> bool {
        self.input_session().is_none() && self.input_target().is_some()
    }

    pub(crate) fn show_content(
        &mut self,
        content: Content,
        agent_program: Option<AgentProgram>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let content_changed = self.content != content;
        if content_changed {
            if !matches!((&self.content, &content),
                (Content::Starting(waiting), Content::Session(live)) if waiting == live)
            {
                if self.focus.is_focused(window) {
                    self.report_focus(false);
                }
                if !matches!(self.subscription, FrameSubscription::Inactive)
                    && let Some(session) = self.session()
                {
                    self.shared.send(ClientMessage::Detach {
                        session: session.clone(),
                    });
                }
                self.reset_subscription();
                self.reset_input();
                self.clear_screen();
            }
            self.content = content;
        }
        self.sync_attachment(window);
        self.set_agent_program(agent_program, cx);
        if content_changed {
            cx.notify();
        }
    }

    pub(crate) fn set_agent_program(
        &mut self,
        agent_program: Option<AgentProgram>,
        cx: &mut Context<Self>,
    ) {
        if self.agent_program != agent_program {
            let reported = self.link_menu_reports_mouse();
            self.agent_program = agent_program;
            if reported != self.link_menu_reports_mouse() {
                self.cancel_pending_link_menu();
            }
            self.refresh_link_mode(cx);
        }
    }

    fn agent_running(&self) -> bool {
        matches!(
            self.agent_program,
            Some(AgentProgram::Claude | AgentProgram::Codex)
        )
    }

    pub(crate) fn link_menu_reports_mouse(&self) -> bool {
        terminal_input::link_menu_reports_mouse(self.screen.mode, self.agent_running())
    }

    fn clear_screen(&mut self) {
        self.screen = Screen::default();
        self.row_paint = RowPaintCache::default();
    }

    fn reset_subscription(&mut self) {
        self.subscription = FrameSubscription::Inactive;
        self.pause_request = None;
        self.pending_input = Vec::new();
        self.composition_waits_for_mode = false;
    }

    fn reset_input(&mut self) {
        self.end_drag();
        self.marked_text.clear();
        self.awaiting_key_text = None;
        self.mouse = MouseState::default();
        self.links = LinkInteraction::default();
        self.keyboard = KeyboardState::default();
    }

    pub(crate) fn reset_attachment(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.subscription,
            FrameSubscription::Active {
                snapshot: Snapshot::AwaitingAttach(_) | Snapshot::WaitingFull | Snapshot::Receiving,
                ..
            }
        ) {
            self.clear_screen();
        }
        self.reset_subscription();
        self.reset_input();
        cx.notify();
    }

    pub(crate) fn set_font_size(&mut self, font_size: f32, cx: &mut Context<Self>) {
        self.font_size = font_size;
        self.metrics = None;
        self.clear_link_hover(cx);
        cx.notify();
    }

    pub(crate) fn set_terminal_font_family(&mut self, font_family: &str, cx: &mut Context<Self>) {
        if self.terminal_font_family.as_ref() != font_family {
            self.terminal_font_family = font_family.to_owned().into();
            self.metrics = None;
            self.clear_link_hover(cx);
            cx.notify();
        }
    }

    pub(crate) fn accepts_frame(&self, frame: &fief_core::protocol::Frame) -> bool {
        self.session() == Some(&frame.session)
            && self.pause_request.is_none()
            && match self.subscription {
                FrameSubscription::Active {
                    snapshot: Snapshot::WaitingFull,
                    ..
                } => frame.full,
                FrameSubscription::Active {
                    snapshot: Snapshot::Receiving | Snapshot::Complete,
                    ..
                } => true,
                _ => false,
            }
    }

    pub(crate) fn frames_attached(&mut self, session: &SessionId, request: u64) {
        if self.session() == Some(session)
            && let FrameSubscription::Active { snapshot, .. } = &mut self.subscription
            && matches!(*snapshot, Snapshot::AwaitingAttach(expected) if expected == request)
        {
            *snapshot = Snapshot::WaitingFull;
        }
    }

    pub(crate) fn frames_paused(&mut self, session: &SessionId, request: u64) {
        if self.session() == Some(session) && self.pause_request == Some(request) {
            self.pause_request = None;
        }
    }

    pub(crate) fn on_alternate_screen(&self) -> bool {
        self.input_session().is_some() && self.screen.mode.contains(TerminalMode::ALT_SCREEN)
    }

    pub(crate) fn apply_frame(
        &mut self,
        frame: fief_core::protocol::Frame,
        path_syntax: impl Fn(&SessionId) -> encoding::ShellPathSyntax,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let more_parts = frame.more_parts;
        let mode_changed = frame.mode != self.screen.mode;
        let menu_allowed =
            terminal_input::link_hover_enabled(frame.mode, false, self.agent_running());
        let changes = self.screen.apply(frame)?;
        if let FrameSubscription::Active { snapshot, .. } = &mut self.subscription
            && !matches!(snapshot, Snapshot::Complete)
        {
            *snapshot = if more_parts {
                Snapshot::Receiving
            } else {
                Snapshot::Complete
            };
        }
        self.update_autoscroll(cx);
        if self
            .links
            .checked_rows()
            .is_some_and(|rows| changes.links_changed(rows))
        {
            self.recheck_link_hover(changes.cwd, cx);
        } else if mode_changed {
            self.refresh_link_mode(cx);
        }
        if changes.viewport_moved || changes.cwd || !menu_allowed {
            self.cancel_pending_link_menu();
        } else {
            if let Some(press) = &mut self.links.press
                && changes.links_changed(&press.rows)
                && !press.recheck(&self.screen)
            {
                self.links.press = None;
                self.mouse.cancel_link_click();
            }
            if let Some(lookup) = &mut self.links.menu_lookup
                && changes.links_changed(&lookup.rows)
                && !lookup.recheck(&self.screen)
            {
                self.links.menu_lookup = None;
            }
        }
        if changes.visible {
            cx.notify();
        }
        if !self.pending_input.is_empty() && self.input_session().is_some() {
            self.replay_input(path_syntax, window, cx);
        }
        Ok(())
    }

    fn send_input(&self, bytes: Vec<u8>) {
        let Some(session) = self.input_session() else {
            return;
        };
        if !bytes.is_empty() {
            self.shared.send(ClientMessage::Input {
                session: session.clone(),
                bytes,
            });
        }
    }

    fn report_focus(&self, focused: bool) {
        if matches!(self.subscription, FrameSubscription::Active { .. })
            && let Some(session) = self.session()
        {
            self.shared.send(ClientMessage::Focus {
                session: session.clone(),
                focused,
            });
        }
    }

    fn select(&mut self, action: SelectAction) {
        if let Some(session) = self.input_session() {
            self.shared.send(ClientMessage::Select {
                session: session.clone(),
                action,
            });
            if let Some(cleared) = &mut self.selection_cleared_on_replay {
                *cleared = action == SelectAction::Clear;
            }
        }
    }

    fn clear_selection(&mut self) {
        if let Some(session) = self.input_session()
            && ((self.screen.has_selection && self.selection_cleared_on_replay != Some(true))
                || self.shared.selection_requested(session))
        {
            self.select(SelectAction::Clear);
        }
    }

    pub(crate) fn select_all(&mut self) {
        if self.waiting_for_input_screen() {
            self.pending_input.push(PendingInput::SelectAll);
        } else {
            self.select(SelectAction::All);
        }
    }

    pub(crate) fn clear_above_cursor(&mut self) {
        if self.waiting_for_input_screen() {
            self.pending_input.push(PendingInput::ClearAboveCursor);
        } else if let Some(session) = self.input_session() {
            self.shared.send(ClientMessage::ClearAboveCursor {
                session: session.clone(),
            });
        }
    }

    pub(crate) fn copy(&mut self) {
        if self.waiting_for_input_screen() {
            self.pending_input.push(PendingInput::Copy);
        } else if let Some(session) = self.input_session() {
            self.shared.copy_selection(session);
        }
    }

    pub(crate) fn paste(&mut self, text: String) {
        self.cancel_pending_link_menu();
        if self.waiting_for_input_screen() {
            self.pending_input.push(PendingInput::Paste(text));
        } else {
            self.clear_selection();
            self.send_input(encoding::paste(&text, self.screen.mode));
        }
    }

    fn paste_image(&mut self) {
        self.cancel_pending_link_menu();
        if self.waiting_for_input_screen() {
            self.pending_input.push(PendingInput::ImagePaste);
        } else if let Some(session) = self.input_session() {
            self.shared.send(ClientMessage::ForwardImagePaste {
                session: session.clone(),
            });
        }
    }

    pub(super) fn paste_clipboard(
        &mut self,
        entries: &[ClipboardEntry],
        path_syntax: impl FnOnce(&SessionId) -> encoding::ShellPathSyntax,
    ) {
        match input::clipboard_paste(entries) {
            Some(ClipboardPaste::Paths(paths)) => self.paste_paths(paths, path_syntax),
            Some(ClipboardPaste::Text(text)) => self.paste(text),
            Some(ClipboardPaste::Image) => self.paste_image(),
            None => {}
        }
    }

    pub(super) fn paste_paths(
        &mut self,
        paths: &[PathBuf],
        path_syntax: impl FnOnce(&SessionId) -> encoding::ShellPathSyntax,
    ) {
        if paths.is_empty() {
            return;
        }
        if self.waiting_for_input_screen() {
            self.cancel_pending_link_menu();
            self.pending_input.push(PendingInput::Paths(paths.to_vec()));
        } else if let Some(session) = self.input_session()
            && let Some(text) = encoding::paths_for_paste(paths, path_syntax(session))
        {
            self.paste(text);
        }
    }

    pub(crate) fn measure_hidden_grid(
        &mut self,
        terminal_size: Size<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_grid(
            size(
                (terminal_size.width - HORIZONTAL_PADDING * 2).max(px(0.0)),
                (terminal_size.height - VERTICAL_PADDING * 2).max(px(0.0)),
            ),
            window,
            cx,
        );
    }

    fn sync_grid(&mut self, area: Size<Pixels>, window: &Window, cx: &mut Context<Self>) {
        let metrics = *self.metrics.get_or_insert_with(|| {
            Metrics::measure(&self.terminal_font_family, self.font_size, window)
        });
        let size = metrics.grid(area);
        if self.grid_size != Some(size) {
            self.grid_size = Some(size);
            self.sync_attachment(window);
            cx.emit(PaneEvent::GridMeasured);
        }
    }

    fn sync_attachment(&mut self, window: &Window) {
        if !self.shared.sessions_listed() {
            return;
        }
        let Content::Session(session) = &self.content else {
            return;
        };
        if !self.visible {
            if !matches!(self.subscription, FrameSubscription::Paused) {
                self.pause_request = Some(self.shared.pause_frames(session));
                self.subscription = FrameSubscription::Paused;
            }
            return;
        }
        let Some(size) = self.grid_size else {
            return;
        };
        match &mut self.subscription {
            FrameSubscription::Active {
                size: previous_size,
                ..
            } if *previous_size != size => {
                self.shared.send(ClientMessage::Resize {
                    session: session.clone(),
                    size,
                });
                *previous_size = size;
            }
            FrameSubscription::Active { .. } => {}
            FrameSubscription::Inactive | FrameSubscription::Paused => {
                let request = self.shared.attach_frames(session, size);
                self.subscription = FrameSubscription::Active {
                    size,
                    snapshot: Snapshot::AwaitingAttach(request),
                };
                if self.focus.is_focused(window) {
                    self.report_focus(true);
                }
            }
        }
    }

    fn view_point(&self, position: Point<Pixels>, for_link: bool) -> Option<ViewPoint> {
        self.input_session()?;
        let bounds = self.bounds?;
        if for_link && !bounds.contains(&position) {
            return None;
        }
        let metrics = self.metrics?;
        let local = position - bounds.origin;
        crate::geometry::terminal_view_point(
            local,
            size(metrics.cell_width, metrics.cell_height),
            self.screen.cols,
            self.screen.rows.len() as u16,
            for_link,
        )
    }

    fn cell_at(&self, position: Point<Pixels>) -> Option<CellPosition> {
        self.view_point(position, false)
            .map(terminal_input::cell_position)
    }

    pub(crate) fn forward_link_menu_press(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let in_terminal = if self.link_menu_reports_mouse() {
            self.bounds.is_some_and(|bounds| {
                let padding = point(HORIZONTAL_PADDING, VERTICAL_PADDING);
                Bounds::from_corners(bounds.origin - padding, bounds.bottom_right() + padding)
                    .contains(&event.position)
            }) && !self.covered_by_floating(event.position)
        } else {
            self.link_cell_at(event.position).is_some()
        };
        if in_terminal {
            self.handle_mouse_down(event, false, window, cx);
        }
        in_terminal
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_mouse_down(event, true, window, cx);
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        offer_link_menu: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let button = input::button(event.button);
        let modifiers = input::modifiers(event.modifiers);
        if !terminal_input::is_secondary_click(button, modifiers) {
            window.focus(&self.focus, cx);
        }
        if event.button == MouseButton::Left {
            self.links.press = None;
        }
        let at = if event.first_mouse {
            None
        } else {
            self.view_point(
                event.position,
                modifiers.platform && event.button == MouseButton::Left,
            )
        };
        match self.mouse.press(
            button,
            modifiers,
            self.screen.mode,
            at,
            event.click_count,
            self.agent_running(),
        ) {
            MousePress::None => {}
            MousePress::OpenLink(cell) => self.open_terminal_link(cell, cx),
            MousePress::Report(bytes) => self.send_input(bytes),
            MousePress::Select(action) => self.select(action),
        }
        if event.button == MouseButton::Left {
            if offer_link_menu {
                self.record_link_press(event.position);
            } else {
                self.mouse.cancel_link_click();
            }
        }
    }

    fn covered_by_floating(&self, position: Point<Pixels>) -> bool {
        self.occluding_bounds
            .as_ref()
            .is_some_and(|occlusion| occlusion.covers(position))
    }

    fn drag_selection(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(bounds) = self.bounds else {
            return;
        };
        if self.covered_by_floating(position) {
            self.autoscroll = None;
            return;
        }
        if position.y >= bounds.top() && position.y <= bounds.bottom() {
            self.autoscroll = None;
        } else {
            self.autoscroll
                .get_or_insert(Autoscroll {
                    position,
                    ticks: None,
                })
                .position = position;
            self.update_autoscroll(cx);
        }
        if let Some(at) = self.view_point(position, false) {
            self.extend_selection(at, None);
        }
    }

    fn autoscroll_target(&self) -> Option<(ViewPoint, i32)> {
        let (autoscroll, bounds, metrics) =
            (self.autoscroll.as_ref()?, self.bounds?, self.metrics?);
        let position = autoscroll.position;
        if self.covered_by_floating(position) {
            return None;
        }
        let lines = |distance: Pixels| (distance / metrics.cell_height).ceil() as i32;
        let scroll = if position.y < bounds.top() {
            lines(bounds.top() - position.y)
        } else if position.y > bounds.bottom() {
            -lines(position.y - bounds.bottom())
        } else {
            return None;
        };
        if !self.screen.can_autoscroll(scroll) {
            return None;
        }
        Some((self.view_point(position, false)?, scroll))
    }

    fn update_autoscroll(&mut self, cx: &mut Context<Self>) {
        if self.autoscroll.is_none() {
            return;
        }
        let can_scroll = self.autoscroll_target().is_some();
        let autoscroll = self
            .autoscroll
            .as_mut()
            .expect("outside drag has a position");
        if !can_scroll {
            autoscroll.ticks = None;
        } else if autoscroll.ticks.is_none() {
            autoscroll.ticks = Some(cx.spawn(async move |pane, cx| {
                loop {
                    cx.background_executor().timer(AUTOSCROLL_INTERVAL).await;
                    let active = pane.update(cx, |pane, _| {
                        if let Some((at, lines)) = pane.autoscroll_target() {
                            pane.extend_selection(at, Some(lines));
                            return true;
                        }
                        if let Some(task) =
                            pane.autoscroll.as_mut().and_then(|drag| drag.ticks.take())
                        {
                            task.detach();
                        }
                        false
                    });
                    if !matches!(active, Ok(true)) {
                        break;
                    }
                }
            }));
        }
    }

    fn extend_selection(&mut self, to: ViewPoint, scroll: Option<i32>) {
        if let (Some(lines), Some(session)) = (scroll, self.input_session()) {
            self.shared.send(ClientMessage::Scroll {
                session: session.clone(),
                scroll: ScrollRequest::Lines(lines),
            });
        }
        if let Some(action) = self.mouse.extend_drag(to, scroll.is_some()) {
            self.select(action);
        }
    }

    fn end_drag(&mut self) {
        self.mouse.end_drag();
        self.links.press = None;
        self.autoscroll = None;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.move_link_pointer(
            self.link_cell_at(event.position),
            event.modifiers.platform,
            cx,
        );
        if let Some(bytes) = self.mouse.motion_report(
            event.pressed_button.map(input::button),
            input::modifiers(event.modifiers),
            self.screen.mode,
            self.cell_at(event.position),
        ) {
            self.send_input(bytes);
        }
    }

    fn on_drag_motion(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self
            .links
            .press
            .as_ref()
            .is_some_and(|press| press.position != event.position)
        {
            self.links.press = None;
            self.mouse.cancel_link_click();
        }
        match self
            .mouse
            .selection_motion(event.pressed_button.map(input::button))
        {
            SelectionMotion::Drag => self.drag_selection(event.position, cx),
            SelectionMotion::EndDrag => self.end_drag(),
            SelectionMotion::None => {}
        }
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let decision = self.mouse.release(
            input::button(event.button),
            input::modifiers(event.modifiers),
            self.screen.mode,
            self.cell_at(event.position),
            self.covered_by_floating(event.position),
            self.agent_running(),
        );
        if decision.end_drag {
            self.autoscroll = None;
        }
        if let Some(bytes) = decision.report {
            self.send_input(bytes);
        }
        if event.button == MouseButton::Left {
            let press = self.links.press.take();
            if let Some(cell) = decision.link_menu
                && let Some(press) = press
                && press.position == event.position
                && self.link_cell_at(event.position) == Some(cell)
            {
                self.request_link_menu(cell, press, window, cx);
            }
        }
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, _: &mut Context<Self>) {
        let Some(metrics) = self.metrics else { return };
        let decision = self.mouse.wheel(
            input::scroll_lines(event.delta, metrics.cell_height),
            self.input_session().is_some(),
            input::modifiers(event.modifiers),
            self.screen.mode,
            self.cell_at(event.position),
        );
        match decision {
            Some(WheelDecision::Report { bytes, repeats }) => {
                self.send_input(bytes.repeat(repeats as usize));
            }
            Some(WheelDecision::SendKeys(bytes)) => self.send_input(bytes),
            Some(WheelDecision::Scroll(scroll)) => self.send_scroll(scroll),
            Some(WheelDecision::Redraw) | None => {}
        }
    }

    pub(crate) fn scroll_primary_screen(&mut self, scroll: ScrollRequest) {
        if self.waiting_for_input_screen() {
            self.pending_input.push(PendingInput::ScrollPrimary(scroll));
        } else if !self.screen.mode.contains(TerminalMode::ALT_SCREEN) {
            self.send_scroll(scroll);
        }
    }

    fn send_scroll(&self, scroll: ScrollRequest) {
        if let Some(session) = self.input_session() {
            self.shared.send(ClientMessage::Scroll {
                session: session.clone(),
                scroll,
            });
        }
    }

    fn cancel_pending_link_menu(&mut self) {
        self.links.press = None;
        self.mouse.cancel_link_click();
        self.links.menu_lookup = None;
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.awaiting_key_text = None;
        let ready = self.input_session().is_some();
        if !ready && self.input_target().is_none() {
            return;
        }
        let option_as_meta = cx.global::<SettingsGlobal>().0.option_as_meta;
        let (key, phase) = input::key_down(event);
        let has_marked_text =
            !self.marked_text.text().is_empty() && !self.composition_waits_for_mode;
        let Some(key_input) =
            terminal_input::terminal_key_input(&key, option_as_meta, has_marked_text)
        else {
            return;
        };
        let meta = key_input == KeyInput::Meta;
        let handled = if ready {
            let press = self.keyboard.press(
                &key,
                phase,
                self.screen.mode,
                option_as_meta,
                has_marked_text,
            );
            self.transmit_key_press(press, |pane, commit_marked_text| {
                if commit_marked_text {
                    let text = pane.marked_text.take();
                    pane.send_input(text.into_bytes());
                    pane.discard_marked_text(cx);
                }
            })
        } else {
            let text = match terminal_input::pending_composition_commit(&key, has_marked_text) {
                PendingCompositionCommit::Commit => {
                    let text = self.marked_text.take();
                    self.discard_marked_text(cx);
                    KeyText::Prefix(text)
                }
                PendingCompositionCommit::WaitForMode => {
                    self.pending_input
                        .push(PendingInput::BeginComposition(self.marked_text.clone()));
                    self.composition_waits_for_mode = true;
                    KeyText::None
                }
                PendingCompositionCommit::Keep => KeyText::None,
            };
            self.pending_input.push(PendingInput::KeyPress {
                keystroke: event.keystroke.clone(),
                phase,
                option_as_meta,
                text,
            });
            meta
        };
        if handled {
            cx.stop_propagation();
        } else if !meta && key.key_char.is_some() {
            self.awaiting_key_text = Some(key.key.to_owned());
        }
    }

    fn on_key_up(&mut self, event: &KeyUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        let option_as_meta = cx.global::<SettingsGlobal>().0.option_as_meta;
        if self.waiting_for_input_screen() {
            self.pending_input.push(PendingInput::KeyRelease(
                event.keystroke.clone(),
                option_as_meta,
            ));
        } else if self.release_key(&event.keystroke, option_as_meta) {
            cx.stop_propagation();
        }
    }

    fn discard_marked_text(&self, cx: &mut Context<Self>) {
        cx.notify();
        #[cfg(target_os = "macos")]
        crate::platform::get(cx).discard_marked_text();
    }

    fn plan(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaintPlan {
        if self.bounds != Some(bounds) {
            if !self.links.spans().is_empty() {
                let pane = cx.entity_id();
                window.defer(cx, move |_, cx| cx.notify(pane));
            }
            self.clear_link_hover(cx);
            self.links.menu_lookup = None;
        }
        self.bounds = Some(bounds);
        self.sync_grid(bounds.size, window, cx);
        let metrics = self.metrics.expect("metrics are measured by sync_grid");
        let focused = self.focus.is_focused(window);
        self.build_plan(metrics, bounds, focused, window, theme(cx))
    }
}

impl Render for TerminalPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let paint_entity = entity.clone();
        let focus = self.focus.clone();
        div()
            .id("terminal")
            .size_full()
            .px(HORIZONTAL_PADDING)
            .py(VERTICAL_PADDING)
            .bg(hsla(self.screen.colors(theme(cx)).background))
            .rounded_b(self.bottom_radius)
            .track_focus(&self.focus)
            .key_context("Terminal")
            .when(!self.links.spans().is_empty(), |terminal| {
                terminal
                    .cursor_pointer()
                    .debug_selector(|| "terminal-link-hover".into())
            })
            .hover_listener_mode(HoverListenerMode::InputModalityIndependent)
            .on_hover(cx.listener(|pane, hovered, _, cx| {
                if !hovered {
                    pane.clear_link_hover(cx);
                }
            }))
            .on_mouse_exit(cx.listener(|pane, _, _, cx| pane.clear_link_hover(cx)))
            .on_key_down(cx.listener(Self::on_key_down))
            .on_key_up(cx.listener(Self::on_key_up))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Right, cx.listener(Self::on_mouse_up))
            .on_scroll(cx.listener(Self::on_scroll))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        entity.update(cx, |this, cx| this.plan(bounds, window, cx))
                    },
                    move |bounds, plan: PaintPlan, window, cx| {
                        window.handle_input(
                            &focus,
                            ElementInputHandler::new(bounds, paint_entity.clone()),
                            cx,
                        );
                        let dragged = paint_entity.clone();
                        let link_menu = paint_entity.clone();
                        window.on_mouse_event(move |_: &MouseDownEvent, phase, _, cx| {
                            if phase == DispatchPhase::Capture
                                && link_menu.read(cx).links.menu_lookup.is_some()
                            {
                                link_menu.update(cx, |pane, _| pane.links.menu_lookup = None);
                            }
                        });
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                            if phase != DispatchPhase::Bubble {
                                return;
                            }
                            dragged.update(cx, |pane, cx| pane.on_drag_motion(event, cx));
                        });
                        plan.paint(window, cx);
                    },
                )
                .size_full(),
            )
    }
}

impl EntityInputHandler for TerminalPane {
    fn accepts_text_input(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let modifiers = window.modifiers();
        !terminal_input::uses_meta(
            input::modifiers(modifiers),
            cx.global::<SettingsGlobal>().0.option_as_meta,
        )
    }

    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let marked = self.marked_text.text();
        let length = marked.encode_utf16().count();
        let range = range.start.min(length)..range.end.min(length);
        *adjusted = Some(range.clone());
        let start = utf16_to_byte(marked, range.start);
        let end = utf16_to_byte(marked, range.end);
        Some(marked[start..end.max(start)].to_string())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.marked_text.selection(),
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        let marked = self.marked_text.text();
        (self.accepts_text_input(window, cx) && !marked.is_empty())
            .then(|| 0..marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.composition_waits_for_mode {
            self.pending_input.push(PendingInput::UnmarkText);
        }
        if !self.marked_text.text().is_empty() {
            self.marked_text.clear();
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.accepts_text_input(window, cx) {
            return;
        }
        self.cancel_pending_link_menu();
        let key = self.awaiting_key_text.take();
        let (text, key, range) = if self.composition_waits_for_mode {
            if !self.marked_text.text().is_empty() {
                self.marked_text.clear();
                cx.notify();
            }
            (text.to_owned(), key, range)
        } else if self.marked_text.text().is_empty() {
            (text.to_owned(), key, None)
        } else {
            let text = self.marked_text.commit(range, text);
            cx.notify();
            (text, None, None)
        };
        if self.waiting_for_input_screen() {
            if let Some(key) = &key
                && let Some(PendingInput::KeyPress {
                    keystroke,
                    text: key_text,
                    ..
                }) = self.pending_input.last_mut()
                && terminal_input::key_matches_committed_text(&input::key(keystroke), key, &text)
            {
                *key_text = match range {
                    Some(range) => KeyText::Replacement(Box::new(TextReplacement { text, range })),
                    None => KeyText::Character(text),
                };
            } else {
                self.pending_input
                    .push(PendingInput::Text { text, key, range });
            }
        } else {
            self.transmit_text(text, key);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.accepts_text_input(window, cx) || self.input_target().is_none() {
            return;
        }
        self.cancel_pending_link_menu();
        self.awaiting_key_text = None;
        if self.composition_waits_for_mode {
            self.pending_input.push(PendingInput::MarkText {
                text: text.to_owned(),
                range: range.clone(),
                selection: selected.clone(),
            });
        }
        if self.marked_text.mark(range, text, selected) {
            cx.notify();
        }
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        self.input_session()?;
        let metrics = self.metrics?;
        let cursor = self.screen.cursor?;
        Some(Bounds::new(
            element_bounds.origin
                + point(
                    metrics.cell_width * f32::from(cursor.col),
                    metrics.cell_height * f32::from(cursor.row),
                ),
            size(metrics.cell_width, metrics.cell_height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
