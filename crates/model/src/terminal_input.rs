use fief_core::protocol::{
    CellSide, ScrollRequest, SelectAction, SelectionKind, SessionInfo, TerminalMode, ViewPoint,
};
use fief_external::terminal_input::{
    self, CellPosition, Key, MetaPressEncoding, Modifiers, MouseButton, MouseReport, Phase,
    ReportedButton, ShellPathSyntax,
};
use std::{collections::HashSet, ops::Range, path::PathBuf};

use crate::text_editing::replace_utf16;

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
        if !attached {
            return None;
        }
        let lines = delta_lines + self.scroll_remainder;
        let whole = lines.trunc();
        self.scroll_remainder = lines - whole;
        let count = whole as i32;
        if count == 0 {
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
}

pub enum KeyPress {
    Scroll(ScrollRequest),
    Send {
        bytes: Vec<u8>,
        commit_marked_text: bool,
    },
    None,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct MarkedText {
    text: String,
    selection: Range<usize>,
}

impl MarkedText {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn selection(&self) -> Range<usize> {
        self.selection.clone()
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.selection = 0..0;
    }

    pub fn take(&mut self) -> String {
        self.selection = 0..0;
        std::mem::take(&mut self.text)
    }

    pub fn commit(
        &mut self,
        range: Option<Range<usize>>,
        text: impl AsRef<str> + Into<String>,
    ) -> String {
        let committed = match range {
            Some(range) => replace_utf16(&self.text, Some(range), text.as_ref()),
            None => text.into(),
        };
        self.clear();
        committed
    }

    pub fn mark(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
    ) -> bool {
        let marked = replace_utf16(&self.text, range, text);
        let length = marked.encode_utf16().count();
        let selection = selection.unwrap_or(length..length);
        self.selection = selection.start.min(length)..selection.end.min(length);
        if self.text == marked {
            return false;
        }
        self.text = marked;
        true
    }
}

pub enum KeyText {
    None,
    Prefix(String),
    Character(String),
    Replacement(Box<TextReplacement>),
}

pub struct TextReplacement {
    pub text: String,
    pub range: Range<usize>,
}

pub enum ReplayedKeyPress {
    Key {
        press: KeyPress,
        prefix: Option<String>,
    },
    Text {
        text: String,
        record_key: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct CompositionUpdate {
    pub changed: bool,
    pub discard: bool,
}

pub struct CompositionReplay {
    mode: TerminalMode,
    live: Option<MarkedText>,
    discard: bool,
}

impl CompositionReplay {
    pub fn new(mode: TerminalMode) -> Self {
        Self {
            mode,
            live: None,
            discard: false,
        }
    }

    pub fn begin(&mut self, marked: &mut MarkedText, queued: MarkedText) {
        self.live = Some(std::mem::replace(marked, queued));
    }

    pub fn key_press(
        &mut self,
        keyboard: &mut KeyboardState,
        marked: &mut MarkedText,
        key: &Key<'_>,
        phase: Phase,
        option_as_meta: bool,
        text: KeyText,
    ) -> ReplayedKeyPress {
        let has_marked_text = self.has_marked_text(marked);
        let press = if !has_marked_text || uses_meta(key.modifiers, option_as_meta) {
            keyboard.press(key, phase, self.mode, option_as_meta, has_marked_text)
        } else {
            KeyPress::None
        };
        match (press, text) {
            (
                press @ KeyPress::Send {
                    commit_marked_text: true,
                    ..
                },
                _,
            ) => {
                self.discard = true;
                ReplayedKeyPress::Key {
                    press,
                    prefix: Some(marked.take()),
                }
            }
            (press @ KeyPress::Send { .. }, KeyText::Prefix(prefix)) => ReplayedKeyPress::Key {
                press,
                prefix: Some(prefix),
            },
            (KeyPress::None, KeyText::Character(text)) => {
                let (text, record_key) = self.text(marked, None, text);
                ReplayedKeyPress::Text { text, record_key }
            }
            (KeyPress::None, KeyText::Replacement(replacement)) => {
                let (text, record_key) =
                    self.text(marked, Some(replacement.range), replacement.text);
                ReplayedKeyPress::Text { text, record_key }
            }
            (press, _) => ReplayedKeyPress::Key {
                press,
                prefix: None,
            },
        }
    }

    pub fn text(
        &mut self,
        marked: &mut MarkedText,
        range: Option<Range<usize>>,
        text: String,
    ) -> (String, bool) {
        self.discard = false;
        if self.has_marked_text(marked) {
            (marked.commit(range, text), false)
        } else {
            (text, true)
        }
    }

    pub fn mark(
        &mut self,
        marked: &mut MarkedText,
        range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
    ) {
        self.discard = false;
        marked.mark(range, text, selection);
    }

    pub fn unmark(&mut self, marked: &mut MarkedText) {
        self.discard = false;
        marked.clear();
    }

    pub fn finish(self, marked: &MarkedText) -> CompositionUpdate {
        CompositionUpdate {
            changed: self.live.as_ref().is_some_and(|live| live != marked),
            discard: self.discard && self.live.is_some_and(|live| !live.text.is_empty()),
        }
    }

    fn has_marked_text(&self, marked: &MarkedText) -> bool {
        self.live.is_some() && !marked.text.is_empty()
    }
}

impl KeyboardState {
    pub fn press(
        &mut self,
        key: &Key<'_>,
        phase: Phase,
        mode: TerminalMode,
        option_as_meta: bool,
        has_marked_text: bool,
    ) -> KeyPress {
        if let Some(scroll) = scroll_shortcut(key, mode) {
            return KeyPress::Scroll(scroll);
        }
        if let Some(bytes) = terminal_input::encode(key, phase, mode, option_as_meta) {
            self.sent_presses.insert(key.key.to_owned());
            return KeyPress::Send {
                bytes,
                commit_marked_text: has_marked_text && uses_meta(key.modifiers, option_as_meta),
            };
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

    pub fn record_text_press(&mut self, key: String) {
        self.sent_presses.insert(key);
    }
}

pub fn uses_meta(modifiers: Modifiers, option_as_meta: bool) -> bool {
    option_as_meta && modifiers.alt && !modifiers.platform
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyInput {
    Terminal,
    Meta,
}

pub fn terminal_key_input(
    key: &Key<'_>,
    option_as_meta: bool,
    has_marked_text: bool,
) -> Option<KeyInput> {
    let meta = uses_meta(key.modifiers, option_as_meta);
    if key.modifiers.platform || (has_marked_text && !meta) {
        return None;
    }
    Some(if meta {
        KeyInput::Meta
    } else {
        KeyInput::Terminal
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingCompositionCommit {
    Keep,
    Commit,
    WaitForMode,
}

pub fn pending_composition_commit(
    key: &Key<'_>,
    has_marked_text: bool,
) -> PendingCompositionCommit {
    if !has_marked_text {
        return PendingCompositionCommit::Keep;
    }
    match terminal_input::meta_press_encoding(key) {
        MetaPressEncoding::Always => PendingCompositionCommit::Commit,
        MetaPressEncoding::WithMode(_) => PendingCompositionCommit::WaitForMode,
        MetaPressEncoding::Never => PendingCompositionCommit::Keep,
    }
}

pub fn key_matches_committed_text(key: &Key<'_>, committed_key: &str, text: &str) -> bool {
    key.key == committed_key && key.key_char == Some(text)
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
pub enum ClipboardPaste<'a> {
    Paths(&'a [PathBuf]),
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

pub fn clipboard_paste<'a>(entries: &[ClipboardEntry<'a>]) -> Option<ClipboardPaste<'a>> {
    match entries.first() {
        Some(ClipboardEntry::Paths(paths)) => {
            (!paths.is_empty()).then_some(ClipboardPaste::Paths(paths))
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
    fn only_meta_keys_are_routed_to_the_terminal_during_composition() {
        assert!(terminal_key_input(&test_key("f", "f"), true, true).is_none());
        assert!(terminal_key_input(&test_key("alt-f", "f"), false, true).is_none());
        assert!(terminal_key_input(&test_key("cmd-alt-f", "f"), true, true).is_none());
        assert_eq!(
            terminal_key_input(&test_key("alt-f", "f"), true, true),
            Some(KeyInput::Meta)
        );
    }

    #[test]
    fn meta_key_composition_commit_is_decided_for_known_and_pending_modes() {
        let mut keyboard = KeyboardState::default();
        let key = test_key("alt-f21", "f21");
        assert_eq!(
            pending_composition_commit(&key, true),
            PendingCompositionCommit::WaitForMode
        );
        assert!(matches!(
            keyboard.press(&key, Phase::Press, TerminalMode::empty(), true, true),
            KeyPress::None
        ));
        assert!(matches!(
            keyboard.press(
                &key,
                Phase::Press,
                TerminalMode::DISAMBIGUATE_ESC_CODES,
                true,
                true
            ),
            KeyPress::Send {
                commit_marked_text: true,
                ..
            }
        ));
        assert_eq!(
            pending_composition_commit(&test_key("alt-f", "f"), true),
            PendingCompositionCommit::Commit
        );
        assert_eq!(
            pending_composition_commit(&test_key("alt-unknown", "unknown"), true),
            PendingCompositionCommit::Keep
        );
        assert_eq!(
            pending_composition_commit(&key, false),
            PendingCompositionCommit::Keep
        );
    }

    #[test]
    fn replay_commits_marked_text_only_if_the_meta_key_is_encoded() {
        for (mode, encodes) in [
            (TerminalMode::empty(), false),
            (TerminalMode::DISAMBIGUATE_ESC_CODES, true),
        ] {
            let mut marked = MarkedText::default();
            marked.mark(None, "한", Some(0..1));
            let queued = marked.clone();
            let mut replay = CompositionReplay::new(mode);
            replay.begin(&mut marked, queued);

            let result = replay.key_press(
                &mut KeyboardState::default(),
                &mut marked,
                &test_key("ctrl-alt-9", "9"),
                Phase::Press,
                true,
                KeyText::None,
            );
            if encodes {
                let ReplayedKeyPress::Key {
                    press:
                        KeyPress::Send {
                            bytes,
                            commit_marked_text: true,
                        },
                    prefix: Some(prefix),
                } = result
                else {
                    panic!("expected the marked text and the encoded Meta key");
                };
                assert_eq!(prefix, "한");
                assert_eq!(bytes, b"\x1b[57;7u");
                assert_eq!((marked.text(), marked.selection()), ("", 0..0));
            } else {
                assert!(matches!(
                    result,
                    ReplayedKeyPress::Key {
                        press: KeyPress::None,
                        prefix: None
                    }
                ));
                assert_eq!((marked.text(), marked.selection()), ("한", 0..1));
            }
            assert_eq!(
                replay.finish(&marked),
                CompositionUpdate {
                    changed: encodes,
                    discard: encodes
                }
            );
        }
    }

    #[test]
    fn replay_applies_edits_to_the_composition_left_by_the_meta_key() {
        let kitty = TerminalMode::DISAMBIGUATE_ESC_CODES;
        for (mode, next_mark, expected, record_key) in [
            (TerminalMode::empty(), None, "한!", false),
            (kitty, None, "!", true),
            (TerminalMode::empty(), Some("글"), "한!글", false),
            (kitty, Some("글"), "글!", false),
        ] {
            let mut queued = MarkedText::default();
            queued.mark(None, "한", None);
            let mut marked = MarkedText::default();
            let mut replay = CompositionReplay::new(mode);
            replay.begin(&mut marked, queued);
            replay.key_press(
                &mut KeyboardState::default(),
                &mut marked,
                &test_key("ctrl-alt-9", "9"),
                Phase::Press,
                true,
                KeyText::None,
            );

            if let Some(text) = next_mark {
                replay.mark(&mut marked, Some(1..1), text, None);
            }
            let (text, records_key) = replay.text(&mut marked, Some(1..1), "!".into());
            assert_eq!((text.as_str(), records_key), (expected, record_key));
            assert_eq!(marked.text(), "");
            assert!(!replay.finish(&marked).discard);
        }
    }

    #[test]
    fn a_commit_matches_the_preceding_key_only_when_its_key_and_text_match() {
        let key = Key {
            key_char: Some("A"),
            ..test_key("shift-a", "a")
        };
        assert!(key_matches_committed_text(&key, "a", "A"));
        assert!(!key_matches_committed_text(&key, "a", "a"));
        assert!(!key_matches_committed_text(&key, "b", "A"));
        assert!(!key_matches_committed_text(
            &test_key("shift-a", "a"),
            "a",
            "A"
        ));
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
    fn wheel_ignores_fractional_deltas_while_waiting_for_input() {
        let mut mouse = MouseState::default();
        let mode = TerminalMode::empty();
        assert_eq!(mouse.wheel(0.75, false, NONE, mode, None), None);
        assert_eq!(mouse.wheel(0.25, true, NONE, mode, None), None);
        assert_eq!(
            mouse.wheel(0.75, true, NONE, mode, None),
            Some(WheelDecision::Scroll(ScrollRequest::Lines(1)))
        );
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
