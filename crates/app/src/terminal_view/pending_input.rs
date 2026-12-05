use super::{TerminalPane, input};
use fief_core::protocol::{ScrollRequest, SessionId};
use fief_external::terminal_input::{Phase, ShellPathSyntax};
use fief_model::terminal_input::{
    CompositionReplay, KeyPress, KeyText, MarkedText, ReplayedKeyPress,
};
use gpui::{Context, Keystroke, Window};
use std::{ops::Range, path::PathBuf};

pub(super) enum PendingInput {
    KeyPress {
        keystroke: Keystroke,
        phase: Phase,
        option_as_meta: bool,
        text: KeyText,
    },
    KeyRelease(Keystroke, bool),
    Text {
        text: String,
        key: Option<String>,
        range: Option<Range<usize>>,
    },
    BeginComposition(MarkedText),
    MarkText {
        text: String,
        range: Option<Range<usize>>,
        selection: Option<Range<usize>>,
    },
    UnmarkText,
    Paste(String),
    Paths(Vec<PathBuf>),
    ImagePaste,
    Copy,
    SelectAll,
    ClearAboveCursor,
    ScrollPrimary(ScrollRequest),
}

impl TerminalPane {
    pub(super) fn replay_input(
        &mut self,
        path_syntax: impl Fn(&SessionId) -> ShellPathSyntax,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection_cleared_on_replay = Some(false);
        self.composition_waits_for_mode = false;
        let mut composition = CompositionReplay::new(self.screen.mode);
        for input in std::mem::take(&mut self.pending_input) {
            match input {
                PendingInput::KeyPress {
                    keystroke,
                    phase,
                    option_as_meta,
                    text,
                } => {
                    match composition.key_press(
                        &mut self.keyboard,
                        &mut self.marked_text,
                        &input::key(&keystroke),
                        phase,
                        option_as_meta,
                        text,
                    ) {
                        ReplayedKeyPress::Key { press, prefix } => {
                            self.transmit_key_press(press, |pane, _| {
                                if let Some(text) = prefix {
                                    pane.send_input(text.into_bytes());
                                }
                            });
                        }
                        ReplayedKeyPress::Text { text, record_key } => {
                            self.transmit_text(text, record_key.then_some(keystroke.key));
                        }
                    }
                }
                PendingInput::KeyRelease(keystroke, option_as_meta) => {
                    self.release_key(&keystroke, option_as_meta);
                }
                PendingInput::Text { text, key, range } => {
                    let (text, record_key) = composition.text(&mut self.marked_text, range, text);
                    self.transmit_text(text, key.filter(|_| record_key));
                }
                PendingInput::BeginComposition(marked) => {
                    composition.begin(&mut self.marked_text, marked);
                }
                PendingInput::MarkText {
                    text,
                    range,
                    selection,
                } => {
                    composition.mark(&mut self.marked_text, range, &text, selection);
                }
                PendingInput::UnmarkText => {
                    composition.unmark(&mut self.marked_text);
                }
                PendingInput::Paste(text) => self.paste(text),
                PendingInput::Paths(paths) => self.paste_paths(&paths, &path_syntax),
                PendingInput::ImagePaste => self.paste_image(),
                PendingInput::Copy => self.copy(),
                PendingInput::SelectAll => self.select_all(),
                PendingInput::ClearAboveCursor => self.clear_above_cursor(),
                PendingInput::ScrollPrimary(scroll) => self.scroll_primary_screen(scroll),
            }
        }
        self.selection_cleared_on_replay = None;
        let update = composition.finish(&self.marked_text);
        if update.discard && window.is_window_active() && self.focus.is_focused(window) {
            self.discard_marked_text(cx);
        } else if update.changed {
            cx.notify();
        }
    }

    pub(super) fn transmit_key_press(
        &mut self,
        press: KeyPress,
        send_prefix: impl FnOnce(&mut Self, bool),
    ) -> bool {
        match press {
            KeyPress::Scroll(scroll) => self.send_scroll(scroll),
            KeyPress::Send {
                bytes,
                commit_marked_text,
            } => {
                self.clear_selection();
                send_prefix(self, commit_marked_text);
                self.send_input(bytes);
            }
            KeyPress::None => return false,
        }
        true
    }

    pub(super) fn release_key(&mut self, keystroke: &Keystroke, option_as_meta: bool) -> bool {
        if let Some(bytes) =
            self.keyboard
                .release(&input::key(keystroke), self.screen.mode, option_as_meta)
        {
            self.send_input(bytes);
            true
        } else {
            false
        }
    }

    pub(super) fn transmit_text(&mut self, text: String, key: Option<String>) {
        if let Some(key) = key {
            self.keyboard.record_text_press(key);
        }
        self.clear_selection();
        self.send_input(text.into_bytes());
    }
}
