mod links;

use super::{
    appearance::theme, client::HostChannel, geometry::FloatingOcclusion, input,
    preferences::SettingsGlobal, settings::terminal_font_family,
};
use crate::theme::hsla;
use fief_core::protocol::TerminalMode;
use fief_core::{
    protocol::{
        AgentProgram, ClientMessage, CursorShape, GridSize, ScrollRequest, SelectAction, SessionId,
        Style, ViewPoint, style_flags,
    },
    theme::Theme,
};
use fief_external::terminal_input::{self as encoding, CellPosition, Phase};
use fief_model::{
    screen::{Screen, selected_text_color},
    terminal_input::{
        self, ClipboardPaste, CopyDecision, KeyPress, KeyboardState, LinkTarget, MousePress,
        MouseState, SelectionMotion, WheelDecision,
    },
    text_editing::{replace_utf16, utf16_to_byte},
};
use gpui::prelude::FluentBuilder;
use gpui::{
    App, Bounds, ClipboardEntry, Context, DispatchPhase, ElementInputHandler, EntityInputHandler,
    EventEmitter, FocusHandle, Focusable, FontStyle, FontWeight, HoverListenerMode,
    InteractiveElement, IntoElement, KeyDownEvent, KeyUpEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, ScrollWheelEvent,
    ShapedLine, SharedString, Size, StatefulInteractiveElement, StrikethroughStyle, Styled, Task,
    TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window, canvas, div, fill, font, outline,
    point, px, size,
};
use links::LinkInteraction;
use std::{ops::Range, rc::Rc, time::Duration};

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
enum Content {
    Empty,
    Session(SessionId),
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
const SCROLL_THUMB_WIDTH: Pixels = px(4.0);
const SCROLL_THUMB_MIN: Pixels = px(12.0);

struct Autoscroll {
    position: Point<Pixels>,
    _ticks: Task<()>,
}

pub(crate) struct TerminalPane {
    shared: Rc<HostChannel>,
    focus: FocusHandle,
    content: Content,
    agent_program: Option<AgentProgram>,
    screen: Screen,
    attached: Option<(SessionId, GridSize)>,
    grid_size: Option<GridSize>,
    awaiting_full: bool,
    terminal_font_family: SharedString,
    font_size: f32,
    metrics: Option<Metrics>,
    marked_text: String,
    marked_selection: Range<usize>,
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
        session: Option<SessionId>,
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
            }),
            cx.intercept_keystrokes(move |_, window, cx| {
                if terminal_focus.is_focused(window)
                    && let Some(pane) = pane.upgrade()
                {
                    pane.update(cx, |pane, _| pane.cancel_pending_link_menu());
                }
            }),
        ];
        Self {
            shared,
            focus,
            content: session.map_or(Content::Empty, Content::Session),
            agent_program: None,
            screen: Screen::default(),
            attached: None,
            grid_size: None,
            awaiting_full: false,
            terminal_font_family: terminal_font_family(
                &cx.global::<SettingsGlobal>().0,
                cx.text_system(),
            )
            .to_owned()
            .into(),
            font_size,
            metrics: None,
            marked_text: String::new(),
            marked_selection: 0..0,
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

    pub(crate) fn invalidate_grid_size(&mut self) {
        self.grid_size = None;
    }

    pub(super) fn input_session(&self) -> Option<&SessionId> {
        if self.awaiting_full {
            return None;
        }
        self.attached.as_ref().map(|(session, _)| session)
    }

    pub(crate) fn show_session(
        &mut self,
        session: Option<SessionId>,
        agent_program: Option<AgentProgram>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let content = session.map_or(Content::Empty, Content::Session);
        let content_changed = self.content != content;
        if content_changed {
            if self.focus.is_focused(window) {
                self.report_focus(false);
            }
            if let Some((session, _)) = self.attached.take() {
                self.shared.send(ClientMessage::Detach { session });
            }
            self.content = content;
            self.reset_input();
        }
        self.sync_attachment(window);
        self.reconcile_unattached_screen(content_changed);
        self.set_agent_program(agent_program, cx);
        if content_changed {
            cx.notify();
        }
    }

    pub(crate) fn shows_session(&self, session: &SessionId) -> bool {
        matches!(&self.content, Content::Session(shown) if shown == session)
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

    fn reconcile_unattached_screen(&mut self, content_changed: bool) {
        if self.attached.is_some() {
            return;
        }
        let was_awaiting_full = std::mem::take(&mut self.awaiting_full);
        if content_changed || was_awaiting_full {
            self.screen = Screen::default();
        }
    }

    fn reset_input(&mut self) {
        self.end_drag();
        self.marked_text.clear();
        self.marked_selection = 0..0;
        self.mouse = MouseState::default();
        self.links = LinkInteraction::default();
        self.keyboard = KeyboardState::default();
    }

    pub(crate) fn reset_attachment(&mut self, cx: &mut Context<Self>) {
        self.attached = None;
        self.reconcile_unattached_screen(false);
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

    pub(crate) fn attached_to(&self, session: &SessionId) -> bool {
        self.attached.as_ref().is_some_and(|(id, _)| id == session)
    }

    pub(crate) fn mode(&self) -> TerminalMode {
        self.screen.mode
    }

    pub(crate) fn apply_frame(
        &mut self,
        frame: fief_core::protocol::Frame,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.awaiting_full && !frame.full {
            return Ok(());
        }
        let mode_changed = frame.mode != self.screen.mode;
        let menu_allowed =
            terminal_input::link_hover_enabled(frame.mode, false, self.agent_running());
        let cwd_changed = frame.cwd.as_deref() != self.screen.cwd();
        let context_changed = self.screen.link_context_changed(&frame);
        let rows_changed = |rows| Screen::link_rows_changed(&frame, rows);
        let hover_changed = context_changed || self.links.checked_rows().is_some_and(rows_changed);
        let press_changed = self
            .links
            .press
            .as_ref()
            .is_some_and(|press| rows_changed(&press.rows));
        let menu_changed = self
            .links
            .menu_lookup
            .as_ref()
            .is_some_and(|lookup| rows_changed(&lookup.rows));
        self.screen.apply(frame)?;
        self.awaiting_full = false;
        if hover_changed {
            self.recheck_link_hover(cwd_changed, cx);
        } else if mode_changed {
            self.refresh_link_mode(cx);
        }
        if context_changed || !menu_allowed {
            self.cancel_pending_link_menu();
        } else {
            if press_changed
                && let Some(press) = &mut self.links.press
                && !press.recheck(&self.screen)
            {
                self.links.press = None;
                self.mouse.cancel_link_click();
            }
            if menu_changed
                && let Some(lookup) = &mut self.links.menu_lookup
                && !lookup.recheck(&self.screen)
            {
                self.links.menu_lookup = None;
            }
        }
        cx.notify();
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
        if let Some((session, _)) = &self.attached {
            self.shared.send(ClientMessage::Focus {
                session: session.clone(),
                focused,
            });
        }
    }

    fn select(&self, action: SelectAction) {
        if let Some(session) = self.input_session() {
            self.shared.send(ClientMessage::Select {
                session: session.clone(),
                action,
            });
        }
    }

    fn clear_selection(&self) {
        self.select(SelectAction::Clear);
    }

    pub(crate) fn select_all(&self) {
        self.select(SelectAction::All);
    }

    pub(crate) fn clear_above_cursor(&self) {
        if let Some(session) = self.input_session() {
            self.shared.send(ClientMessage::ClearAboveCursor {
                session: session.clone(),
            });
        }
    }

    pub(crate) fn copy_decision(&self) -> CopyDecision {
        terminal_input::copy_decision(
            self.input_session().is_some(),
            self.screen.has_selection,
            self.screen.mode,
        )
    }

    pub(crate) fn copy(&self) {
        match self.copy_decision() {
            CopyDecision::Program => {
                for phase in [Phase::Press, Phase::Release] {
                    if let Some(bytes) = encoding::encode_copy(phase, self.screen.mode) {
                        self.send_input(bytes);
                    }
                }
            }
            CopyDecision::Selection | CopyDecision::RequestHostSelection => self.copy_selection(),
            CopyDecision::Unattached => {}
        }
    }

    fn copy_selection(&self) {
        if let Some(session) = self.input_session() {
            self.shared.send(ClientMessage::CopySelection {
                session: session.clone(),
            });
        }
    }

    pub(crate) fn paste(&mut self, text: &str, cx: &mut Context<Self>) {
        self.cancel_pending_link_menu();
        self.clear_selection();
        self.send_input(encoding::paste(text, self.screen.mode));
        cx.notify();
    }

    pub(super) fn paste_clipboard(
        &mut self,
        entries: &[ClipboardEntry],
        syntax: encoding::ShellPathSyntax,
        cx: &mut Context<Self>,
    ) {
        match input::clipboard_paste(entries, syntax) {
            Some(ClipboardPaste::Text(text)) => self.paste(&text, cx),
            Some(ClipboardPaste::Image) => {
                self.cancel_pending_link_menu();
                if let Some(session) = self.input_session() {
                    self.shared.send(ClientMessage::ForwardImagePaste {
                        session: session.clone(),
                    });
                }
            }
            None => {}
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
        let (Content::Session(session), Some(size)) = (&self.content, self.grid_size) else {
            return;
        };
        match &mut self.attached {
            Some((_, previous_size)) if *previous_size != size => {
                self.shared.send(ClientMessage::Resize {
                    session: session.clone(),
                    size,
                });
                *previous_size = size;
            }
            Some(_) => {}
            None => {
                self.shared.send(ClientMessage::Attach {
                    session: session.clone(),
                    size,
                });
                self.attached = Some((session.clone(), size));
                self.awaiting_full = true;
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
        } else if let Some(autoscroll) = &mut self.autoscroll {
            autoscroll.position = position;
        } else {
            self.autoscroll = Some(Autoscroll {
                position,
                _ticks: cx.spawn(async move |pane, cx| {
                    loop {
                        cx.background_executor().timer(AUTOSCROLL_INTERVAL).await;
                        if pane.update(cx, |pane, _| pane.autoscroll_tick()).is_err() {
                            break;
                        }
                    }
                }),
            });
        }
        if let Some(at) = self.view_point(position, false) {
            self.extend_selection(at, None);
        }
    }

    fn autoscroll_tick(&mut self) {
        let (Some(autoscroll), Some(bounds), Some(metrics)) =
            (&self.autoscroll, self.bounds, self.metrics)
        else {
            return;
        };
        let position = autoscroll.position;
        if self.covered_by_floating(position) {
            self.autoscroll = None;
            return;
        }
        let lines = |distance: Pixels| (distance / metrics.cell_height).ceil() as i32;
        let scroll = if position.y < bounds.top() {
            lines(bounds.top() - position.y)
        } else {
            -lines(position.y - bounds.bottom())
        };
        if let Some(at) = self.view_point(position, false) {
            self.extend_selection(at, Some(scroll));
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

    fn on_scroll(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(metrics) = self.metrics else { return };
        let decision = self.mouse.wheel(
            input::scroll_lines(event.delta, metrics.cell_height),
            self.input_session().is_some(),
            input::modifiers(event.modifiers),
            self.screen.mode,
            self.cell_at(event.position),
        );
        match decision {
            None => return,
            Some(WheelDecision::Report { bytes, repeats }) => {
                for _ in 0..repeats {
                    self.send_input(bytes.clone());
                }
            }
            Some(WheelDecision::SendKeys(bytes)) => self.send_input(bytes),
            Some(WheelDecision::Scroll(scroll)) => self.send_scroll(scroll),
            Some(WheelDecision::Redraw) => {}
        }
        cx.notify();
    }

    pub(crate) fn scroll_primary_screen(&self, scroll: ScrollRequest) {
        if !self.screen.mode.contains(TerminalMode::ALT_SCREEN) {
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
        let (key, phase) = input::key_down(event);
        let decision = self.keyboard.press(
            &key,
            phase,
            self.screen.mode,
            cx.global::<SettingsGlobal>().0.option_as_meta,
            self.input_session().is_some(),
            !self.marked_text.is_empty(),
        );
        match decision {
            KeyPress::Scroll(scroll) => {
                self.send_scroll(scroll);
                cx.stop_propagation();
            }
            KeyPress::Send {
                bytes,
                commit_marked_text,
            } => {
                self.clear_selection();
                if commit_marked_text {
                    self.send_input(self.marked_text.as_bytes().to_vec());
                    self.marked_text.clear();
                    self.marked_selection = 0..0;
                    #[cfg(target_os = "macos")]
                    crate::platform::get(cx).discard_marked_text();
                }
                self.send_input(bytes);
                cx.stop_propagation();
                cx.notify();
            }
            KeyPress::None => {}
        }
    }

    fn on_key_up(&mut self, event: &KeyUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(bytes) = self.keyboard.release(
            &input::key(&event.keystroke),
            self.screen.mode,
            cx.global::<SettingsGlobal>().0.option_as_meta,
        ) {
            self.send_input(bytes);
            cx.stop_propagation();
        }
    }

    fn plan(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaintPlan {
        if self.bounds != Some(bounds) {
            self.clear_link_hover(cx);
            self.links.menu_lookup = None;
        }
        self.bounds = Some(bounds);
        self.sync_grid(bounds.size, window, cx);
        let metrics = self.metrics.expect("metrics are measured by sync_grid");
        let focused = self.focus.is_focused(window);
        build_plan(self, metrics, bounds, focused, window, theme(cx))
    }
}

struct PaintPlan {
    quads: Vec<gpui::PaintQuad>,
    lines: Vec<(Point<Pixels>, ShapedLine)>,
    overlay: Vec<gpui::PaintQuad>,
    overlay_lines: Vec<(Point<Pixels>, ShapedLine)>,
    line_height: Pixels,
}

fn text_run(font_family: &SharedString, len: usize, style: &Style, color: u32) -> TextRun {
    let mut face = font(font_family.clone());
    if style.flags & style_flags::BOLD != 0 {
        face.weight = FontWeight::BOLD;
    }
    if style.flags & style_flags::ITALIC != 0 {
        face.style = FontStyle::Italic;
    }
    let decoration = hsla(style.underline_color.unwrap_or(color));
    TextRun {
        len,
        font: face,
        color: hsla(color),
        background_color: None,
        underline: (style.flags & style_flags::ANY_UNDERLINE != 0).then(|| UnderlineStyle {
            thickness: px(1.0),
            color: Some(decoration),
            wavy: style.flags & style_flags::UNDERCURL != 0,
        }),
        strikethrough: (style.flags & style_flags::STRIKEOUT != 0).then(|| StrikethroughStyle {
            thickness: px(1.0),
            color: Some(hsla(color)),
        }),
    }
}

fn shape(window: &Window, text: String, run: TextRun, metrics: Metrics, grid: bool) -> ShapedLine {
    window.text_system().shape_line(
        SharedString::from(text),
        metrics.font_size,
        &[run],
        grid.then_some(metrics.cell_width),
    )
}

fn build_plan(
    pane: &TerminalPane,
    metrics: Metrics,
    bounds: Bounds<Pixels>,
    focused: bool,
    window: &Window,
    theme: &Theme,
) -> PaintPlan {
    let screen = &pane.screen;
    let font_family = &pane.terminal_font_family;
    let marked_text = &pane.marked_text;
    let colors = screen.colors(theme);
    let mut plan = PaintPlan {
        quads: Vec::new(),
        lines: Vec::new(),
        overlay: Vec::new(),
        overlay_lines: Vec::new(),
        line_height: metrics.cell_height,
    };
    let cell_origin = |row: u16, col: u16| {
        bounds.origin
            + point(
                metrics.cell_width * f32::from(col),
                metrics.cell_height * f32::from(row),
            )
    };
    let cells_bounds = |row: u16, start: u16, end: u16| {
        Bounds::new(
            cell_origin(row, start),
            size(
                metrics.cell_width * f32::from(end - start),
                metrics.cell_height,
            ),
        )
    };

    let mut hover_spans = pane.links.spans().iter().peekable();
    for (row_index, row) in screen.rows.iter().enumerate() {
        let row_index = row_index as u16;
        let hover_cols = hover_spans
            .next_if(|span| span.row == row_index)
            .map(|span| &span.cols);
        let is_selected = |col| {
            screen
                .selection
                .is_some_and(|selection| selection.contains(row_index, col))
        };
        let mut run: Option<(u16, u32)> = None;
        let flush_background = |run: &mut Option<(u16, u32)>, end: u16, plan: &mut PaintPlan| {
            if let Some((start, color)) = run.take() {
                plan.quads
                    .push(fill(cells_bounds(row_index, start, end), hsla(color)));
            }
        };
        for (col, cell) in row.cells.iter().enumerate() {
            let col = col as u16;
            let color = if is_selected(col) {
                Some(theme.selection)
            } else {
                cell.style.bg
            };
            match (run, color) {
                (Some((_, current)), Some(color)) if current == color => {}
                (_, Some(color)) => {
                    flush_background(&mut run, col, &mut plan);
                    run = Some((col, color));
                }
                (_, None) => flush_background(&mut run, col, &mut plan),
            }
        }
        flush_background(&mut run, row.cells.len() as u16, &mut plan);

        let mut batch = String::new();
        let mut batch_style: Option<(Style, u16)> = None;
        let flush_text = |batch: &mut String,
                          batch_style: &mut Option<(Style, u16)>,
                          plan: &mut PaintPlan| {
            if let Some((style, start)) = batch_style.take() {
                let text = std::mem::take(batch);
                let trimmed = text.trim_end_matches(' ');
                let keep =
                    if style.flags & (style_flags::ANY_UNDERLINE | style_flags::STRIKEOUT) != 0 {
                        &text
                    } else {
                        trimmed
                    };
                if !keep.is_empty() {
                    let color = style.fg;
                    let line = shape(
                        window,
                        keep.to_string(),
                        text_run(font_family, keep.len(), &style, color),
                        metrics,
                        true,
                    );
                    plan.lines.push((cell_origin(row_index, start), line));
                }
            }
        };
        for (col, cell) in row.cells.iter().enumerate() {
            let col = col as u16;
            let mut style = cell.style;
            let flags = style.flags;
            if flags & style_flags::WIDE_SPACER != 0 {
                continue;
            }
            if flags & style_flags::HIDDEN != 0 {
                flush_text(&mut batch, &mut batch_style, &mut plan);
                continue;
            }
            if is_selected(col) {
                style.fg = selected_text_color(theme, style.fg);
            }
            if hover_cols.is_some_and(|cols| cols.contains(&col)) {
                style.flags |= style_flags::UNDERLINE;
            }
            let mut text = String::from(cell.ch);
            for (_, mark) in row.zerowidth.iter().filter(|(at, _)| *at == col) {
                text.push_str(mark);
            }
            if flags & style_flags::WIDE != 0 {
                flush_text(&mut batch, &mut batch_style, &mut plan);
                let line = shape(
                    window,
                    text.clone(),
                    text_run(font_family, text.len(), &style, style.fg),
                    metrics,
                    false,
                );
                plan.lines.push((cell_origin(row_index, col), line));
                continue;
            }
            if batch_style.is_some_and(|(current, _)| current != style) {
                flush_text(&mut batch, &mut batch_style, &mut plan);
            }
            if batch_style.is_none() {
                if cell.ch == ' '
                    && style.flags & (style_flags::ANY_UNDERLINE | style_flags::STRIKEOUT) == 0
                    && text.len() == 1
                {
                    continue;
                }
                batch_style = Some((style, col));
            }
            batch.push_str(&text);
        }
        flush_text(&mut batch, &mut batch_style, &mut plan);
    }

    if let Some(cursor) = screen
        .cursor
        .filter(|cursor| usize::from(cursor.row) < screen.rows.len())
    {
        let cell = screen.rows[usize::from(cursor.row)]
            .cells
            .get(usize::from(cursor.col));
        let wide = cell.is_some_and(|cell| cell.style.flags & style_flags::WIDE != 0);
        let width = if wide { 2 } else { 1 };
        let origin = cell_origin(cursor.row, cursor.col);
        let block = Bounds::new(
            origin,
            size(metrics.cell_width * width as f32, metrics.cell_height),
        );
        if !marked_text.is_empty() {
            let mut style = Style {
                fg: colors.foreground,
                bg: None,
                flags: style_flags::UNDERLINE,
                underline_color: None,
            };
            style.underline_color = Some(colors.cursor);
            let line = shape(
                window,
                marked_text.to_string(),
                text_run(font_family, marked_text.len(), &style, colors.foreground),
                metrics,
                false,
            );
            let width = line.width.max(metrics.cell_width);
            plan.overlay.push(fill(
                Bounds::new(origin, size(width, metrics.cell_height)),
                hsla(colors.background),
            ));
            plan.overlay_lines.push((origin, line));
        } else if let Some(cursor_shape) = cursor.visible_shape {
            if !focused {
                plan.overlay.push(outline(
                    block,
                    hsla(colors.cursor),
                    gpui::BorderStyle::Solid,
                ));
            } else {
                match cursor_shape {
                    CursorShape::Block => {
                        plan.overlay.push(fill(block, hsla(colors.cursor)));
                        if let Some(cell) = cell.filter(|cell| cell.ch != ' ') {
                            let mut text = String::from(cell.ch);
                            for (_, mark) in screen.rows[usize::from(cursor.row)]
                                .zerowidth
                                .iter()
                                .filter(|(at, _)| *at == cursor.col)
                            {
                                text.push_str(mark);
                            }
                            let line = shape(
                                window,
                                text.clone(),
                                text_run(font_family, text.len(), &cell.style, colors.background),
                                metrics,
                                false,
                            );
                            plan.overlay_lines.push((origin, line));
                        }
                    }
                    CursorShape::Beam => {
                        plan.overlay.push(fill(
                            Bounds::new(origin, size(px(2.0), metrics.cell_height)),
                            hsla(colors.cursor),
                        ));
                    }
                    CursorShape::Underline => {
                        let y = origin + point(px(0.0), metrics.cell_height - px(2.0));
                        plan.overlay.push(fill(
                            Bounds::new(y, size(block.size.width, px(2.0))),
                            hsla(colors.cursor),
                        ));
                    }
                }
            }
        }
    }
    if screen.display_offset > 0 {
        let rows = screen.rows.len() as f32;
        let history = screen.history_size as f32;
        let height = bounds.size.height;
        let thumb = (height * (rows / (rows + history))).max(SCROLL_THUMB_MIN);
        let from_top = (height - thumb) * (1.0 - screen.display_offset as f32 / history);
        plan.overlay.push(fill(
            Bounds::new(
                point(bounds.right() - SCROLL_THUMB_WIDTH, bounds.top() + from_top),
                size(SCROLL_THUMB_WIDTH, thumb),
            ),
            hsla(theme.text_muted).opacity(0.5),
        ));
    }
    plan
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
            .on_scroll_wheel(cx.listener(Self::on_scroll))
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
                            dragged.update(cx, |pane, cx| {
                                if pane
                                    .links
                                    .press
                                    .as_ref()
                                    .is_some_and(|press| press.position != event.position)
                                {
                                    pane.links.press = None;
                                    pane.mouse.cancel_link_click();
                                }
                                match pane
                                    .mouse
                                    .selection_motion(event.pressed_button.map(input::button))
                                {
                                    SelectionMotion::Drag => {
                                        pane.drag_selection(event.position, cx)
                                    }
                                    SelectionMotion::EndDrag => pane.end_drag(),
                                    SelectionMotion::None => {}
                                }
                            });
                        });
                        for quad in plan.quads {
                            window.paint_quad(quad);
                        }
                        for (origin, line) in &plan.lines {
                            let _ = line.paint(
                                *origin,
                                plan.line_height,
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );
                        }
                        for quad in plan.overlay {
                            window.paint_quad(quad);
                        }
                        for (origin, line) in &plan.overlay_lines {
                            let _ = line.paint(
                                *origin,
                                plan.line_height,
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );
                        }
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
        let length = self.marked_text.encode_utf16().count();
        let range = range.start.min(length)..range.end.min(length);
        *adjusted = Some(range.clone());
        let start = utf16_to_byte(&self.marked_text, range.start);
        let end = utf16_to_byte(&self.marked_text, range.end);
        Some(self.marked_text[start..end.max(start)].to_string())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.marked_selection.clone(),
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        (self.accepts_text_input(window, cx) && !self.marked_text.is_empty())
            .then(|| 0..self.marked_text.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if !self.marked_text.is_empty() {
            self.marked_text.clear();
            self.marked_selection = 0..0;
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
        self.keyboard.committed_text(!self.marked_text.is_empty());
        let committed = if self.marked_text.is_empty() {
            text.to_string()
        } else {
            replace_utf16(&self.marked_text, range, text)
        };
        self.marked_text.clear();
        self.marked_selection = 0..0;
        self.clear_selection();
        self.send_input(committed.into_bytes());
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.accepts_text_input(window, cx) || self.input_session().is_none() {
            return;
        }
        self.cancel_pending_link_menu();
        self.keyboard.marked_text();
        self.marked_text = replace_utf16(&self.marked_text, range, text);
        let length = self.marked_text.encode_utf16().count();
        let selected = selected.unwrap_or(length..length);
        self.marked_selection = selected.start.min(length)..selected.end.min(length);
        cx.notify();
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
