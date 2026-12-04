use fief_external::terminal_input as external;
use fief_model::terminal_input::{self, ClipboardPaste};
use gpui::{ClipboardEntry, KeyDownEvent, Keystroke, Modifiers, MouseButton, ScrollDelta};

pub(crate) fn modifiers(value: Modifiers) -> external::Modifiers {
    external::Modifiers {
        shift: value.shift,
        alt: value.alt,
        control: value.control,
        platform: value.platform,
        function: value.function,
    }
}

pub(crate) fn key(value: &Keystroke) -> external::Key<'_> {
    external::Key {
        key: &value.key,
        key_char: value.key_char.as_deref(),
        modifiers: modifiers(value.modifiers),
    }
}

pub(crate) fn key_down(event: &KeyDownEvent) -> (external::Key<'_>, external::Phase) {
    let phase = if event.is_held {
        external::Phase::Repeat
    } else {
        external::Phase::Press
    };
    (key(&event.keystroke), phase)
}

pub(crate) fn button(value: MouseButton) -> external::MouseButton {
    match value {
        MouseButton::Left => external::MouseButton::Left,
        MouseButton::Middle => external::MouseButton::Middle,
        MouseButton::Right => external::MouseButton::Right,
        MouseButton::Navigate(_) => external::MouseButton::Other,
    }
}

pub(crate) fn scroll_lines(delta: ScrollDelta, cell_height: gpui::Pixels) -> f32 {
    match delta {
        ScrollDelta::Lines(delta) => delta.y,
        ScrollDelta::Pixels(delta) => f32::from(delta.y) / f32::from(cell_height),
    }
}

pub(crate) fn clipboard_paste(
    entries: &[ClipboardEntry],
    syntax: external::ShellPathSyntax,
) -> Option<ClipboardPaste> {
    let entries: Vec<_> = entries
        .iter()
        .map(|entry| match entry {
            ClipboardEntry::ExternalPaths(paths) => {
                terminal_input::ClipboardEntry::Paths(paths.paths())
            }
            ClipboardEntry::String(string) => terminal_input::ClipboardEntry::Text(&string.text),
            ClipboardEntry::Image(image) => terminal_input::ClipboardEntry::Image {
                has_data: !image.bytes.is_empty(),
            },
        })
        .collect();
    terminal_input::clipboard_paste(&entries, syntax)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fief_core::protocol::{ScrollRequest, TerminalMode};
    use gpui::{ExternalPaths, Image, ImageFormat};
    use terminal_input::{KeyPress, KeyboardState};

    fn clipboard_paste(entries: &[ClipboardEntry]) -> Option<ClipboardPaste> {
        super::clipboard_paste(entries, external::ShellPathSyntax::AnsiC)
    }

    fn scroll_from_key(key: &external::Key<'_>, mode: TerminalMode) -> Option<ScrollRequest> {
        match KeyboardState::default().press(key, external::Phase::Press, mode, false, true, false)
        {
            KeyPress::Scroll(request) => Some(request),
            KeyPress::Send { .. } | KeyPress::None => None,
        }
    }

    #[test]
    fn shift_navigation_keystrokes_scroll_only_in_the_primary_screen() {
        for modifier in ["shift", "cmd"] {
            for (name, scroll) in [
                ("pageup", ScrollRequest::PageUp),
                ("pagedown", ScrollRequest::PageDown),
                ("home", ScrollRequest::Top),
                ("end", ScrollRequest::Bottom),
            ] {
                let binding = format!("{modifier}-{name}");
                let keystroke = Keystroke::parse(&binding).unwrap();
                let key = key(&keystroke);
                assert_eq!(
                    scroll_from_key(&key, TerminalMode::empty()),
                    (modifier == "shift").then_some(scroll),
                    "{binding}"
                );
                assert_eq!(
                    scroll_from_key(&key, TerminalMode::ALT_SCREEN),
                    None,
                    "{binding}"
                );
                assert_eq!(
                    external::encode(
                        &key,
                        external::Phase::Press,
                        TerminalMode::ALT_SCREEN,
                        false
                    )
                    .is_some(),
                    modifier == "shift",
                    "{binding}"
                );
            }
        }
    }

    #[test]
    fn other_keystrokes_do_not_trigger_scroll_shortcuts() {
        for binding in [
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
            let keystroke = Keystroke::parse(binding).unwrap();
            assert_eq!(
                scroll_from_key(&key(&keystroke), TerminalMode::empty()),
                None,
                "{binding}"
            );
        }
    }

    #[test]
    fn clipboard_files_take_precedence_over_finder_names() {
        let entries = [
            ClipboardEntry::ExternalPaths(ExternalPaths(
                ["/tmp/my file".into()].into_iter().collect(),
            )),
            String::from("my file").into(),
        ];
        assert_eq!(
            clipboard_paste(&entries),
            Some(ClipboardPaste::Text(r"/tmp/my\ file ".into()))
        );
        let with_control = [
            ClipboardEntry::ExternalPaths(ExternalPaths(
                ["/tmp/line\nbreak".into()].into_iter().collect(),
            )),
            String::from("line\nbreak").into(),
        ];
        assert_eq!(
            clipboard_paste(&with_control),
            Some(ClipboardPaste::Text(r"$'/tmp/line\x0A\x62reak' ".into()))
        );
    }

    #[test]
    fn clipboard_image_requests_paste_only_with_data() {
        let image = [Image::from_bytes(ImageFormat::Png, vec![1]).into()];
        assert_eq!(clipboard_paste(&image), Some(ClipboardPaste::Image));
        assert_eq!(clipboard_paste(&[Image::empty().into()]), None);
    }

    #[test]
    fn clipboard_plain_text_is_pasted_as_written() {
        assert_eq!(
            clipboard_paste(&[String::from("one\ntwo").into()]),
            Some(ClipboardPaste::Text("one\ntwo".into()))
        );
        assert_eq!(clipboard_paste(&[String::new().into()]), None);
        assert_eq!(clipboard_paste(&[]), None);
    }
}
