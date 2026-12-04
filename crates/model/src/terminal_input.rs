use fief_core::protocol::{
    CellSide, ScrollRequest, SelectAction, SelectionKind, SessionInfo, TerminalMode, ViewPoint,
};
use fief_external::terminal_input::{
    self, CellPosition, Key, Modifiers, MouseButton, MouseReport, Phase, ReportedButton,
    ShellPathSyntax,
};
use std::{collections::HashSet, path::PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    Url(String),
    Path(PathBuf),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkMenuAction {
    Open,
    Reveal,
    Copy,
}

pub fn link_menu_items(target: &LinkTarget) -> &'static [(LinkMenuAction, &'static str)] {
    use LinkMenuAction::*;
    match target {
        LinkTarget::Url(_) => &[(Open, "Open Link"), (Copy, "Copy Link")],
        LinkTarget::Path(_) => &[
            (Open, "Open"),
            (Reveal, "Show in Finder"),
            (Copy, "Copy Path"),
        ],
    }
}

pub fn link_hover_enabled(mode: TerminalMode, command: bool, agent_running: bool) -> bool {
    command || link_menu_enabled(mode, agent_running)
}

fn link_menu_enabled(mode: TerminalMode, agent_running: bool) -> bool {
    agent_running || !mouse_captured(mode)
}

pub fn link_menu_reports_mouse(mode: TerminalMode, agent_running: bool) -> bool {
    agent_running && mouse_captured(mode)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyDecision {
    Selection,
    Program,
    RequestHostSelection,
    Unattached,
}

impl CopyDecision {
    pub(crate) fn menu_enabled(self) -> bool {
        matches!(self, Self::Selection | Self::Program)
    }
}

pub fn copy_decision(attached: bool, has_selection: bool, mode: TerminalMode) -> CopyDecision {
    if !attached {
        CopyDecision::Unattached
    } else if has_selection {
        CopyDecision::Selection
    } else if mouse_captured(mode)
        && mode
            .intersects(TerminalMode::DISAMBIGUATE_ESC_CODES | TerminalMode::REPORT_ALL_KEYS_AS_ESC)
    {
        CopyDecision::Program
    } else {
        CopyDecision::RequestHostSelection
    }
}

fn mouse_captured(mode: TerminalMode) -> bool {
    mode.intersects(
        TerminalMode::MOUSE_REPORT_CLICK | TerminalMode::MOUSE_DRAG | TerminalMode::MOUSE_MOTION,
    )
}

fn mouse_reporting(mode: TerminalMode, modifiers: Modifiers) -> bool {
    !modifiers.shift && mouse_captured(mode)
}

pub fn is_secondary_click(button: MouseButton, modifiers: Modifiers) -> bool {
    button == MouseButton::Right || (button == MouseButton::Left && modifiers.control)
}

fn reported_button(button: MouseButton) -> Option<ReportedButton> {
    match button {
        MouseButton::Left => Some(ReportedButton::Left),
        MouseButton::Middle => Some(ReportedButton::Middle),
        _ => None,
    }
}

#[derive(Default)]
pub struct MouseState {
    reported_buttons: [bool; 2],
    secondary_button_pressed: bool,
    reported_cell: Option<CellPosition>,
    selection_drag: Option<ViewPoint>,
    link_click: Option<CellPosition>,
    scroll_remainder: f32,
}

#[derive(Debug, PartialEq)]
pub enum MousePress {
    OpenLink(CellPosition),
    Report(Vec<u8>),
    Select(SelectAction),
    None,
}

#[derive(Debug, PartialEq, Eq)]
pub struct MouseRelease {
    pub end_drag: bool,
    pub report: Option<Vec<u8>>,
    pub link_menu: Option<CellPosition>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WheelDecision {
    Report { bytes: Vec<u8>, repeats: u32 },
    SendKeys(Vec<u8>),
    Scroll(ScrollRequest),
    Redraw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionMotion {
    Drag,
    EndDrag,
    None,
}

impl MouseState {
    pub fn press(
        &mut self,
        button: MouseButton,
        modifiers: Modifiers,
        mode: TerminalMode,
        at: Option<ViewPoint>,
        click_count: usize,
        agent_running: bool,
    ) -> MousePress {
        if button == MouseButton::Left {
            self.link_click = None;
        }
        if is_secondary_click(button, modifiers) {
            if button == MouseButton::Right {
                self.secondary_button_pressed = true;
            }
            return MousePress::None;
        }
        let Some(at) = at else {
            return MousePress::None;
        };
        let cell = cell_position(at);
        if modifiers.platform && button == MouseButton::Left {
            return MousePress::OpenLink(cell);
        }
        if button == MouseButton::Left
            && click_count == 1
            && modifiers == Modifiers::default()
            && link_menu_enabled(mode, agent_running)
        {
            self.link_click = Some(cell);
        }
        if mouse_reporting(mode, modifiers) {
            if let Some(button) = reported_button(button)
                && let Some(bytes) =
                    terminal_input::encode_mouse(mode, MouseReport::Press(button), cell, modifiers)
            {
                self.reported_buttons[button as usize] = true;
                self.reported_cell = Some(cell);
                return MousePress::Report(bytes);
            }
            return MousePress::None;
        }
        if button != MouseButton::Left {
            return MousePress::None;
        }
        self.selection_drag = Some(at);
        if click_count == 1 && modifiers.shift && !mouse_captured(mode) {
            MousePress::Select(SelectAction::Extend { to: at })
        } else {
            let kind = match click_count {
                1 => SelectionKind::Simple,
                2 => SelectionKind::Word,
                _ => SelectionKind::Line,
            };
            MousePress::Select(SelectAction::Start { kind, at })
        }
    }

    pub fn motion_report(
        &mut self,
        pressed: Option<MouseButton>,
        modifiers: Modifiers,
        mode: TerminalMode,
        cell: Option<CellPosition>,
    ) -> Option<Vec<u8>> {
        if pressed == Some(MouseButton::Right)
            || (pressed == Some(MouseButton::Left)
                && !self.reported_buttons[ReportedButton::Left as usize])
        {
            return None;
        }
        let cell = cell.filter(|&cell| self.reported_cell != Some(cell))?;
        let reported = match self.reported_buttons {
            [true, _] => Some(ReportedButton::Left),
            [false, true] => Some(ReportedButton::Middle),
            [false, false] => None,
        };
        let report = if reported.is_some()
            && mode.intersects(TerminalMode::MOUSE_DRAG | TerminalMode::MOUSE_MOTION)
        {
            MouseReport::Motion(reported)
        } else if reported.is_none()
            && mode.contains(TerminalMode::MOUSE_MOTION)
            && mouse_reporting(mode, modifiers)
        {
            MouseReport::Motion(None)
        } else {
            return None;
        };
        let bytes = terminal_input::encode_mouse(mode, report, cell, modifiers)?;
        self.reported_cell = Some(cell);
        Some(bytes)
    }

    pub fn release(
        &mut self,
        button: MouseButton,
        modifiers: Modifiers,
        mode: TerminalMode,
        cell: Option<CellPosition>,
        occluded: bool,
        agent_running: bool,
    ) -> MouseRelease {
        let released = if button == MouseButton::Right {
            if std::mem::take(&mut self.secondary_button_pressed) {
                return MouseRelease {
                    end_drag: false,
                    report: None,
                    link_menu: None,
                };
            }
            MouseButton::Left
        } else {
            button
        };
        let end_drag = released == MouseButton::Left;
        let link_menu = self.link_click.filter(|&pressed| {
            button == MouseButton::Left
                && modifiers == Modifiers::default()
                && link_menu_enabled(mode, agent_running)
                && !occluded
                && cell == Some(pressed)
        });
        if end_drag {
            self.end_drag();
        }
        let mut report = None;
        if let Some(button) = reported_button(released)
            && self.reported_buttons[button as usize]
        {
            self.reported_buttons[button as usize] = false;
            let cell = if occluded { self.reported_cell } else { cell };
            if let Some(cell) = cell
                && let Some(bytes) = terminal_input::encode_mouse(
                    mode,
                    MouseReport::Release(button),
                    cell,
                    modifiers,
                )
            {
                self.reported_cell = Some(cell);
                report = Some(bytes);
            }
        }
        MouseRelease {
            end_drag,
            report,
            link_menu,
        }
    }

    pub fn wheel(
        &mut self,
        delta_lines: f32,
        attached: bool,
        modifiers: Modifiers,
        mode: TerminalMode,
        cell: Option<CellPosition>,
    ) -> Option<WheelDecision> {
        let lines = delta_lines + self.scroll_remainder;
        let whole = lines.trunc();
        self.scroll_remainder = lines - whole;
        let count = whole as i32;
        if count == 0 || !attached {
            return None;
        }
        Some(if mouse_reporting(mode, modifiers) {
            let report = MouseReport::Wheel { up: count > 0 };
            match cell.and_then(|cell| terminal_input::encode_mouse(mode, report, cell, modifiers))
            {
                Some(bytes) => WheelDecision::Report {
                    bytes,
                    repeats: count.unsigned_abs().min(20),
                },
                None => WheelDecision::Redraw,
            }
        } else if mode.contains(TerminalMode::ALT_SCREEN | TerminalMode::ALTERNATE_SCROLL) {
            WheelDecision::SendKeys(terminal_input::alternate_scroll(count, mode))
        } else {
            WheelDecision::Scroll(ScrollRequest::Lines(count))
        })
    }

    pub fn selection_motion(&self, pressed: Option<MouseButton>) -> SelectionMotion {
        match (self.selection_drag, pressed) {
            (Some(_), Some(MouseButton::Left)) => SelectionMotion::Drag,
            (Some(_), _) => SelectionMotion::EndDrag,
            (None, _) => SelectionMotion::None,
        }
    }

    pub fn extend_drag(&mut self, at: ViewPoint, scroll: bool) -> Option<SelectAction> {
        if scroll || self.selection_drag.is_some_and(|last| last != at) {
            self.cancel_link_click();
            self.selection_drag = Some(at);
            Some(SelectAction::Extend { to: at })
        } else {
            None
        }
    }

    pub fn end_drag(&mut self) {
        self.selection_drag = None;
        self.cancel_link_click();
    }

    pub fn link_click_cell(&self) -> Option<CellPosition> {
        self.link_click
    }

    pub fn cancel_link_click(&mut self) {
        self.link_click = None;
    }
}

pub fn view_point(x: f32, y: f32, cols: u16, rows: u16) -> Option<ViewPoint> {
    if cols == 0 || rows == 0 {
        return None;
    }
    let col = x.floor().clamp(0.0, f32::from(cols - 1));
    let row = y.floor().clamp(0.0, f32::from(rows - 1));
    let side = if x >= col + 1.0 || (x >= col && x - col >= 0.5) {
        CellSide::Right
    } else {
        CellSide::Left
    };
    Some(ViewPoint {
        row: row as u16,
        col: col as u16,
        side,
    })
}

pub fn link_view_point(x: f32, y: f32, cols: u16, rows: u16) -> Option<ViewPoint> {
    if (0.0..f32::from(cols)).contains(&x) && (0.0..f32::from(rows)).contains(&y) {
        view_point(x, y, cols, rows)
    } else {
        None
    }
}

pub fn cell_position(at: ViewPoint) -> CellPosition {
    CellPosition {
        row: at.row,
        col: at.col,
    }
}

#[cfg(test)]
#[test]
fn command_click_rejects_coordinates_outside_the_text_grid() {
    let command = Modifiers {
        platform: true,
        ..Modifiers::default()
    };
    let press = |x, y| {
        MouseState::default().press(
            MouseButton::Left,
            command,
            TerminalMode::empty(),
            link_view_point(x, y, 4, 3),
            1,
            false,
        )
    };
    for (x, y) in [(-0.1, 1.0), (4.0, 1.0), (1.0, -0.1), (1.0, 3.0)] {
        assert_eq!(press(x, y), MousePress::None);
    }
    assert_eq!(
        press(0.0, 0.0),
        MousePress::OpenLink(CellPosition { row: 0, col: 0 })
    );
    assert_eq!(
        press(3.9, 2.9),
        MousePress::OpenLink(CellPosition { row: 2, col: 3 })
    );
}

#[derive(Default)]
pub struct KeyboardState {
    sent_presses: HashSet<String>,
    awaiting_text: Option<String>,
}

pub enum KeyPress {
    Scroll(ScrollRequest),
    Send {
        bytes: Vec<u8>,
        commit_marked_text: bool,
    },
    None,
}

impl KeyboardState {
    pub fn press(
        &mut self,
        key: &Key<'_>,
        phase: Phase,
        mode: TerminalMode,
        option_as_meta: bool,
        attached: bool,
        has_marked_text: bool,
    ) -> KeyPress {
        self.awaiting_text = None;
        let meta = uses_meta(key.modifiers, option_as_meta);
        if (has_marked_text && !meta) || !attached {
            return KeyPress::None;
        }
        if let Some(scroll) = scroll_shortcut(key, mode) {
            return KeyPress::Scroll(scroll);
        }
        if let Some(bytes) = terminal_input::encode(key, phase, mode, option_as_meta) {
            self.sent_presses.insert(key.key.to_owned());
            return KeyPress::Send {
                bytes,
                commit_marked_text: meta && has_marked_text,
            };
        }
        if !meta && key.key_char.is_some() && !key.modifiers.platform {
            self.awaiting_text = Some(key.key.to_owned());
        }
        KeyPress::None
    }

    pub fn release(
        &mut self,
        key: &Key<'_>,
        mode: TerminalMode,
        option_as_meta: bool,
    ) -> Option<Vec<u8>> {
        if !self.sent_presses.remove(key.key) {
            return None;
        }
        terminal_input::encode(key, Phase::Release, mode, option_as_meta)
    }

    pub fn committed_text(&mut self, was_marked: bool) {
        let key = self.awaiting_text.take();
        if !was_marked {
            self.sent_presses.extend(key);
        }
    }

    pub fn marked_text(&mut self) {
        self.awaiting_text = None;
    }
}

pub fn uses_meta(modifiers: Modifiers, option_as_meta: bool) -> bool {
    option_as_meta && modifiers.alt && !modifiers.platform
}

fn scroll_shortcut(key: &Key<'_>, mode: TerminalMode) -> Option<ScrollRequest> {
    if mode.contains(TerminalMode::ALT_SCREEN)
        || key.modifiers
            != (Modifiers {
                shift: true,
                ..Modifiers::default()
            })
    {
        return None;
    }
    match key.key {
        "pageup" => Some(ScrollRequest::PageUp),
        "pagedown" => Some(ScrollRequest::PageDown),
        "home" => Some(ScrollRequest::Top),
        "end" => Some(ScrollRequest::Bottom),
        _ => None,
    }
}

pub enum ClipboardEntry<'a> {
    Paths(&'a [PathBuf]),
    Text(&'a str),
    Image { has_data: bool },
}

#[derive(Debug, PartialEq, Eq)]
pub enum ClipboardPaste {
    Text(String),
    Image,
}

pub fn shell_path_syntax(session: Option<&SessionInfo>) -> ShellPathSyntax {
    match session {
        Some(info) if info.process.as_deref().unwrap_or(&info.shell) == "fish" => {
            ShellPathSyntax::Fish
        }
        _ => ShellPathSyntax::AnsiC,
    }
}

pub fn clipboard_paste(
    entries: &[ClipboardEntry<'_>],
    syntax: ShellPathSyntax,
) -> Option<ClipboardPaste> {
    match entries.first() {
        Some(ClipboardEntry::Paths(paths)) => {
            terminal_input::paths_for_paste(paths, syntax).map(ClipboardPaste::Text)
        }
        Some(ClipboardEntry::Image { has_data: true }) => Some(ClipboardPaste::Image),
        _ => {
            let text: String = entries
                .iter()
                .filter_map(|entry| match entry {
                    ClipboardEntry::Text(text) => Some(*text),
                    _ => None,
                })
                .collect();
            (!text.is_empty()).then_some(ClipboardPaste::Text(text))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key<'a>(binding: &str, key: &'a str) -> Key<'a> {
        let modifiers: Vec<_> = binding.split('-').collect();
        let modifiers = &modifiers[..modifiers.len() - 1];
        Key {
            key,
            key_char: None,
            modifiers: Modifiers {
                shift: modifiers.contains(&"shift"),
                control: modifiers.contains(&"ctrl"),
                platform: modifiers.contains(&"cmd"),
                alt: modifiers.contains(&"alt"),
                function: modifiers.contains(&"fn"),
            },
        }
    }

    #[test]
    fn only_shift_navigation_keys_scroll_the_primary_screen_from_key_down() {
        for modifier in ["shift", "cmd"] {
            for (key, scroll) in [
                ("pageup", ScrollRequest::PageUp),
                ("pagedown", ScrollRequest::PageDown),
                ("home", ScrollRequest::Top),
                ("end", ScrollRequest::Bottom),
            ] {
                let keystroke = test_key(&format!("{modifier}-{key}"), key);
                assert_eq!(
                    scroll_shortcut(&keystroke, TerminalMode::empty()),
                    (modifier == "shift").then_some(scroll),
                    "{modifier}-{key}"
                );
                assert_eq!(scroll_shortcut(&keystroke, TerminalMode::ALT_SCREEN), None);
                assert_eq!(
                    terminal_input::encode(
                        &keystroke,
                        Phase::Press,
                        TerminalMode::ALT_SCREEN,
                        false
                    )
                    .is_some(),
                    modifier == "shift"
                );
            }
        }
        for keys in [
            "pageup",
            "shift-cmd-pageup",
            "ctrl-shift-pageup",
            "ctrl-cmd-pageup",
            "alt-shift-pageup",
            "alt-cmd-pageup",
            "fn-shift-pageup",
            "fn-cmd-pageup",
            "shift-up",
            "cmd-down",
        ] {
            let keystroke = test_key(keys, keys.rsplit('-').next().unwrap());
            assert_eq!(
                scroll_shortcut(&keystroke, TerminalMode::empty()),
                None,
                "{keys}"
            );
        }
    }
}

#[cfg(test)]
mod mouse_tests {
    use super::*;

    fn capture() -> TerminalMode {
        TerminalMode::MOUSE_DRAG | TerminalMode::SGR_MOUSE
    }
    const AT: ViewPoint = ViewPoint {
        row: 1,
        col: 2,
        side: CellSide::Left,
    };
    const NEXT: ViewPoint = ViewPoint {
        row: 2,
        col: 3,
        side: CellSide::Right,
    };
    const NONE: Modifiers = Modifiers {
        shift: false,
        alt: false,
        control: false,
        platform: false,
        function: false,
    };
    const CONTROL: Modifiers = Modifiers {
        control: true,
        ..NONE
    };
    const SHIFT: Modifiers = Modifiers {
        shift: true,
        ..NONE
    };

    #[test]
    fn link_hover_uses_mouse_reporting_agent_and_command() {
        for mode in [TerminalMode::empty(), capture()] {
            for agent_running in [false, true] {
                for command in [false, true] {
                    assert_eq!(
                        link_hover_enabled(mode, command, agent_running),
                        mode == TerminalMode::empty() || agent_running || command,
                        "{mode:?}, agent={agent_running}, command={command}"
                    );
                }
            }
        }
    }

    #[test]
    fn link_menu_offers_only_single_stationary_clicks_without_changing_mouse_reports() {
        for mode in [TerminalMode::empty(), capture()] {
            for agent_running in [false, true] {
                for command in [false, true] {
                    let modifiers = Modifiers {
                        platform: command,
                        ..NONE
                    };
                    for (click_count, moved) in [(1, false), (1, true), (2, false), (3, false)] {
                        let mut mouse = MouseState::default();
                        let button = MouseButton::Left;
                        let press = mouse.press(
                            button,
                            modifiers,
                            mode,
                            Some(AT),
                            click_count,
                            agent_running,
                        );
                        let reported = mode == capture() && !command;
                        let expected_press = if command {
                            MousePress::OpenLink(cell_position(AT))
                        } else if reported {
                            MousePress::Report(b"\x1b[<0;3;2M".to_vec())
                        } else {
                            let kind = [
                                SelectionKind::Simple,
                                SelectionKind::Word,
                                SelectionKind::Line,
                            ][click_count - 1];
                            MousePress::Select(SelectAction::Start { kind, at: AT })
                        };
                        assert_eq!(press, expected_press);

                        let release_at = if moved { NEXT } else { AT };
                        let release = mouse.release(
                            button,
                            modifiers,
                            mode,
                            Some(cell_position(release_at)),
                            false,
                            agent_running,
                        );
                        let expected_report = if moved {
                            b"\x1b[<0;4;3m"
                        } else {
                            b"\x1b[<0;3;2m"
                        };
                        assert_eq!(
                            release.report.as_deref(),
                            reported.then_some(expected_report.as_slice())
                        );
                        let menu = !command
                            && !moved
                            && click_count == 1
                            && (mode == TerminalMode::empty() || agent_running);
                        assert_eq!(
                            release.link_menu,
                            menu.then_some(cell_position(AT)),
                            "{mode:?}, agent={agent_running}, command={command}, count={click_count}, moved={moved}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn only_an_unmoved_single_click_offers_the_link_menu() {
        for (modifiers, mode, click_count, focus_only, moved, menu) in [
            (NONE, TerminalMode::empty(), 1, false, false, true),
            (NONE, TerminalMode::empty(), 1, false, true, false),
            (NONE, TerminalMode::empty(), 2, false, false, false),
            (NONE, TerminalMode::empty(), 3, false, false, false),
            (NONE, TerminalMode::empty(), 1, true, false, false),
            (SHIFT, TerminalMode::empty(), 1, false, false, false),
            (NONE, capture(), 1, false, false, false),
            (
                Modifiers {
                    platform: true,
                    ..NONE
                },
                capture(),
                1,
                false,
                false,
                false,
            ),
        ] {
            let mut mouse = MouseState::default();
            let press = mouse.press(
                MouseButton::Left,
                modifiers,
                mode,
                (!focus_only).then_some(AT),
                click_count,
                false,
            );
            match (modifiers, focus_only, mode, click_count) {
                (_, true, _, _) => assert_eq!(press, MousePress::None),
                (Modifiers { platform: true, .. }, _, _, _) => {
                    assert_eq!(press, MousePress::OpenLink(cell_position(AT)));
                }
                (_, _, mode, _) if mode == capture() => {
                    assert!(matches!(press, MousePress::Report(_)))
                }
                (SHIFT, _, _, _) => {
                    assert_eq!(press, MousePress::Select(SelectAction::Extend { to: AT }))
                }
                (_, _, _, count) => assert_eq!(
                    press,
                    MousePress::Select(SelectAction::Start {
                        kind: [
                            SelectionKind::Simple,
                            SelectionKind::Word,
                            SelectionKind::Line
                        ][count - 1],
                        at: AT,
                    })
                ),
            }
            if moved {
                assert_eq!(
                    mouse.extend_drag(NEXT, false),
                    Some(SelectAction::Extend { to: NEXT })
                );
            }
            assert_eq!(
                mouse
                    .release(
                        MouseButton::Left,
                        modifiers,
                        mode,
                        Some(cell_position(AT)),
                        false,
                        false,
                    )
                    .link_menu,
                menu.then_some(cell_position(AT))
            );
        }
    }

    #[test]
    fn link_menu_actions_match_the_target() {
        use LinkMenuAction::*;
        assert_eq!(
            link_menu_items(&LinkTarget::Url("https://example.com".into())),
            &[(Open, "Open Link"), (Copy, "Copy Link")]
        );
        assert_eq!(
            link_menu_items(&LinkTarget::Path("/tmp".into())),
            &[
                (Open, "Open"),
                (Reveal, "Show in Finder"),
                (Copy, "Copy Path")
            ]
        );
    }

    #[test]
    fn secondary_pane_presses_open_the_menu_without_reporting_or_changing_selection() {
        for mode in [TerminalMode::empty(), capture()] {
            for (button, modifiers) in [(MouseButton::Right, NONE), (MouseButton::Left, CONTROL)] {
                for focus_only in [false, true] {
                    let mut mouse = MouseState::default();
                    assert!(matches!(
                        mouse.press(MouseButton::Left, SHIFT, mode, Some(AT), 2, false),
                        MousePress::Select(_)
                    ));
                    assert!(is_secondary_click(button, modifiers));
                    assert_eq!(
                        mouse.press(
                            button,
                            modifiers,
                            mode,
                            (!focus_only).then_some(NEXT),
                            2,
                            false
                        ),
                        MousePress::None
                    );
                    assert_eq!(
                        mouse.selection_motion(Some(MouseButton::Left)),
                        SelectionMotion::Drag
                    );
                    assert_eq!(mouse.extend_drag(AT, false), None);
                    assert_eq!(
                        mouse.motion_report(
                            Some(button),
                            modifiers,
                            mode,
                            Some(cell_position(NEXT))
                        ),
                        None
                    );
                }
            }
        }
    }

    #[test]
    fn right_release_consumes_a_right_press_or_releases_the_left_button() {
        for (press_modifiers, right_pressed, end_drag, report) in [
            (SHIFT, true, false, None),
            (SHIFT, false, true, None),
            (NONE, true, false, None),
            (NONE, false, true, Some(b"\x1b[<16;4;3m".as_slice())),
        ] {
            let mut mouse = MouseState::default();
            mouse.press(
                MouseButton::Left,
                press_modifiers,
                capture(),
                Some(AT),
                1,
                false,
            );
            if right_pressed {
                assert_eq!(
                    mouse.press(MouseButton::Right, NONE, capture(), Some(NEXT), 1, false),
                    MousePress::None
                );
            }
            let release = mouse.release(
                MouseButton::Right,
                CONTROL,
                capture(),
                Some(cell_position(NEXT)),
                false,
                false,
            );
            assert_eq!(release.end_drag, end_drag);
            assert_eq!(release.report.as_deref(), report);
            let subsequent = mouse.release(
                MouseButton::Left,
                NONE,
                capture(),
                Some(cell_position(NEXT)),
                false,
                false,
            );
            let expected =
                (press_modifiers == NONE && right_pressed).then_some(b"\x1b[<0;4;3m".as_slice());
            assert_eq!(subsequent.report.as_deref(), expected);
        }
    }

    #[test]
    fn shift_drag_selects_text_while_an_unmodified_drag_reports_mouse_events() {
        for (modifiers, press, motion, selection, release) in [
            (
                SHIFT,
                MousePress::Select(SelectAction::Start {
                    kind: SelectionKind::Simple,
                    at: AT,
                }),
                None,
                SelectionMotion::Drag,
                None,
            ),
            (
                NONE,
                MousePress::Report(b"\x1b[<0;3;2M".to_vec()),
                Some(b"\x1b[<32;4;3M".as_slice()),
                SelectionMotion::None,
                Some(b"\x1b[<0;4;3m".as_slice()),
            ),
        ] {
            let mut mouse = MouseState::default();
            let button = MouseButton::Left;
            assert_eq!(
                mouse.press(button, modifiers, capture(), Some(AT), 1, false),
                press
            );
            assert_eq!(
                mouse
                    .motion_report(
                        Some(button),
                        modifiers,
                        capture(),
                        Some(cell_position(NEXT))
                    )
                    .as_deref(),
                motion
            );
            assert_eq!(mouse.selection_motion(Some(button)), selection);
            if selection == SelectionMotion::Drag {
                assert_eq!(
                    mouse.extend_drag(NEXT, false),
                    Some(SelectAction::Extend { to: NEXT })
                );
            }
            let decision = mouse.release(
                button,
                modifiers,
                capture(),
                Some(cell_position(NEXT)),
                false,
                false,
            );
            assert!(decision.end_drag);
            assert_eq!(decision.report.as_deref(), release);
            assert_eq!(mouse.selection_motion(Some(button)), SelectionMotion::None);
        }
    }

    #[test]
    fn copy_and_menu_use_the_same_selection_and_kitty_rules() {
        use crate::menu::{Command, Item, TargetKind, menu_items};
        let kitty = TerminalMode::DISAMBIGUATE_ESC_CODES;
        let all_keys = TerminalMode::REPORT_ALL_KEYS_AS_ESC;
        for (attached, selection, mode, expected, enabled) in [
            (
                false,
                true,
                capture() | kitty,
                CopyDecision::Unattached,
                false,
            ),
            (true, true, capture() | kitty, CopyDecision::Selection, true),
            (
                true,
                true,
                TerminalMode::empty(),
                CopyDecision::Selection,
                true,
            ),
            (true, false, capture() | kitty, CopyDecision::Program, true),
            (
                true,
                false,
                capture() | all_keys,
                CopyDecision::Program,
                true,
            ),
            (
                true,
                false,
                capture() | TerminalMode::REPORT_EVENT_TYPES,
                CopyDecision::RequestHostSelection,
                false,
            ),
            (
                true,
                false,
                kitty | all_keys,
                CopyDecision::RequestHostSelection,
                false,
            ),
            (
                true,
                false,
                capture(),
                CopyDecision::RequestHostSelection,
                false,
            ),
            (
                true,
                false,
                TerminalMode::empty(),
                CopyDecision::RequestHostSelection,
                false,
            ),
        ] {
            let decision = copy_decision(attached, selection, mode);
            assert_eq!(decision, expected);
            let items = menu_items(
                TargetKind::Pane { can_split: true },
                attached,
                decision,
                false,
                false,
                1,
            );
            assert!(items.iter().any(|item| matches!(item, Item::Command { command: Command::Copy, enabled: actual, .. } if *actual == enabled)));
        }
    }

    #[test]
    fn wheel_reports_captured_buttons_uses_alternate_scroll_and_scrolls_back() {
        let alternate = TerminalMode::ALT_SCREEN | TerminalMode::ALTERNATE_SCROLL;
        for (mode, modifiers, delta, expected) in [
            (
                alternate,
                NONE,
                2.,
                WheelDecision::SendKeys(b"\x1b[A\x1b[A".to_vec()),
            ),
            (
                alternate | TerminalMode::APP_CURSOR,
                NONE,
                -2.,
                WheelDecision::SendKeys(b"\x1bOB\x1bOB".to_vec()),
            ),
            (
                capture() | alternate,
                NONE,
                31.,
                WheelDecision::Report {
                    bytes: b"\x1b[<64;3;2M".to_vec(),
                    repeats: 20,
                },
            ),
            (
                capture(),
                NONE,
                -1.,
                WheelDecision::Report {
                    bytes: b"\x1b[<65;3;2M".to_vec(),
                    repeats: 1,
                },
            ),
            (
                capture() | alternate,
                SHIFT,
                -1.,
                WheelDecision::SendKeys(b"\x1b[B".to_vec()),
            ),
            (
                capture(),
                SHIFT,
                3.,
                WheelDecision::Scroll(ScrollRequest::Lines(3)),
            ),
            (
                TerminalMode::empty(),
                NONE,
                -2.,
                WheelDecision::Scroll(ScrollRequest::Lines(-2)),
            ),
            (
                TerminalMode::ALT_SCREEN,
                NONE,
                2.,
                WheelDecision::Scroll(ScrollRequest::Lines(2)),
            ),
        ] {
            let mut mouse = MouseState::default();
            assert_eq!(
                mouse.wheel(delta, true, modifiers, mode, Some(cell_position(AT))),
                Some(expected)
            );
        }
    }
}
