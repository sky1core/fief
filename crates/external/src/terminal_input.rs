use fief_core::protocol::TerminalMode;
use std::{fmt::Write as _, os::unix::ffi::OsStrExt, path::PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub platform: bool,
    pub function: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Key<'a> {
    pub key: &'a str,
    pub key_char: Option<&'a str>,
    pub modifiers: Modifiers,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellPosition {
    pub row: u16,
    pub col: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Press,
    Repeat,
    Release,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Named {
    Enter,
    Tab,
    Backspace,
    Escape,
    Space,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    F(u8),
}

impl Named {
    fn parse(key: &str) -> Option<Self> {
        Some(match key {
            "enter" => Self::Enter,
            "tab" => Self::Tab,
            "backspace" => Self::Backspace,
            "escape" => Self::Escape,
            "space" => Self::Space,
            "up" => Self::Up,
            "down" => Self::Down,
            "left" => Self::Left,
            "right" => Self::Right,
            "home" => Self::Home,
            "end" => Self::End,
            "pageup" => Self::PageUp,
            "pagedown" => Self::PageDown,
            "insert" => Self::Insert,
            "delete" => Self::Delete,
            _ => {
                let number: u8 = key.strip_prefix('f')?.parse().ok()?;
                if !(1..=35).contains(&number) {
                    return None;
                }
                Self::F(number)
            }
        })
    }

    fn has_text(self) -> bool {
        matches!(
            self,
            Self::Enter | Self::Tab | Self::Backspace | Self::Escape | Self::Space
        )
    }
}

const SHIFT: u8 = 1;
const ALT: u8 = 2;
const CONTROL: u8 = 4;
const SUPER: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetaPressEncoding {
    Always,
    WithMode(TerminalMode),
    Never,
}

pub fn meta_press_encoding(key: &Key<'_>) -> MetaPressEncoding {
    match Named::parse(key.key) {
        Some(Named::F(21..=35)) => {
            MetaPressEncoding::WithMode(TerminalMode::KITTY_KEYBOARD_PROTOCOL)
        }
        Some(_) => MetaPressEncoding::Always,
        None if key.key.chars().count() != 1 => MetaPressEncoding::Never,
        None if key.modifiers.control && control_byte(key.key).is_none() => {
            MetaPressEncoding::WithMode(
                TerminalMode::DISAMBIGUATE_ESC_CODES | TerminalMode::REPORT_ALL_KEYS_AS_ESC,
            )
        }
        None => MetaPressEncoding::Always,
    }
}

pub fn encode(
    keystroke: &Key<'_>,
    phase: Phase,
    mode: TerminalMode,
    option_as_meta: bool,
) -> Option<Vec<u8>> {
    if keystroke.modifiers.platform {
        return None;
    }
    encode_keystroke(keystroke, phase, mode, option_as_meta)
}

pub fn encode_copy(phase: Phase, mode: TerminalMode) -> Option<Vec<u8>> {
    let keystroke = Key {
        modifiers: Modifiers {
            platform: true,
            ..Default::default()
        },
        key: "c",
        key_char: None,
    };
    encode_keystroke(
        &keystroke,
        phase,
        mode | TerminalMode::DISAMBIGUATE_ESC_CODES,
        false,
    )
}

fn encode_keystroke(
    keystroke: &Key<'_>,
    phase: Phase,
    mode: TerminalMode,
    option_as_meta: bool,
) -> Option<Vec<u8>> {
    let modifiers = &keystroke.modifiers;
    let named = Named::parse(keystroke.key);
    let meta = option_as_meta && modifiers.alt;
    let text_key = named.is_none_or(Named::has_text);
    let kitty_meta_modes = if text_key {
        TerminalMode::DISAMBIGUATE_ESC_CODES | TerminalMode::REPORT_ALL_KEYS_AS_ESC
    } else {
        TerminalMode::KITTY_KEYBOARD_PROTOCOL
    };
    let kitty_meta = meta && mode.intersects(kitty_meta_modes);
    let legacy_meta = meta && !kitty_meta;
    let legacy_meta_text = legacy_meta && text_key;
    let alt = modifiers.alt && !legacy_meta;
    let mut mods = if modifiers.platform { SUPER } else { 0 };
    if modifiers.shift {
        mods |= SHIFT;
    }
    if modifiers.control {
        mods |= CONTROL;
    }
    if kitty_meta || (alt && named.is_some_and(|named| !named.has_text())) {
        mods |= ALT;
    }

    let reports_release = mode.contains(TerminalMode::REPORT_EVENT_TYPES)
        && (mode.contains(TerminalMode::REPORT_ALL_KEYS_AS_ESC)
            || !matches!(named, Some(Named::Enter | Named::Tab | Named::Backspace)))
        && !legacy_meta_text;
    if phase == Phase::Release && !reports_release {
        return None;
    }
    if phase == Phase::Release || kitty_meta {
        return non_empty(build_sequence(
            keystroke, named, mods, mode, phase, kitty_meta,
        ));
    }

    if legacy_meta
        && matches!(named, Some(Named::Left | Named::Right))
        && let Some(bytes) = legacy_binding(
            named,
            modifiers.shift,
            modifiers.alt,
            modifiers.control,
            mode,
            phase,
        )
    {
        return Some(bytes);
    }

    let mut bytes = if let Some(bytes) =
        legacy_binding(named, modifiers.shift, alt, modifiers.control, mode, phase)
    {
        bytes
    } else {
        let text = legacy_text(keystroke, named, legacy_meta);
        if !legacy_meta_text && should_build_sequence(named, text.as_deref(), mods, mode) {
            non_empty(build_sequence(keystroke, named, mods, mode, phase, false))?
        } else if named.is_some() || modifiers.control || legacy_meta {
            text?.into_bytes()
        } else {
            return None;
        }
    };
    if legacy_meta {
        bytes.insert(0, b'\x1b');
    }
    Some(bytes)
}

fn non_empty(bytes: Vec<u8>) -> Option<Vec<u8>> {
    (!bytes.is_empty()).then_some(bytes)
}

fn legacy_text(keystroke: &Key<'_>, named: Option<Named>, meta: bool) -> Option<String> {
    let control = keystroke.modifiers.control;
    match named {
        Some(Named::Enter) => Some("\r".into()),
        Some(Named::Tab) => Some("\t".into()),
        Some(Named::Backspace) => Some(if control { "\x08" } else { "\x7f" }.into()),
        Some(Named::Escape) => Some("\x1b".into()),
        Some(Named::Space) => Some(if control { "\0" } else { " " }.into()),
        Some(_) => None,
        None if control => control_byte(keystroke.key).map(|byte| char::from(byte).to_string()),
        None if meta => {
            let mut chars = keystroke.key.chars();
            let (Some(ch), None) = (chars.next(), chars.next()) else {
                return None;
            };
            Some(if keystroke.modifiers.shift {
                ch.to_uppercase().collect()
            } else {
                ch.to_string()
            })
        }
        None => keystroke
            .key_char
            .filter(|text| !text.is_empty())
            .map(str::to_owned),
    }
}

fn control_byte(key: &str) -> Option<u8> {
    let mut chars = key.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some(match ch.to_ascii_lowercase() {
        ch @ 'a'..='z' => ch as u8 - b'a' + 1,
        '@' | '2' | ' ' => 0,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '-' | '/' | '7' => 0x1f,
        '?' | '8' => 0x7f,
        _ => return None,
    })
}

fn legacy_binding(
    named: Option<Named>,
    shift: bool,
    alt: bool,
    control: bool,
    mode: TerminalMode,
    phase: Phase,
) -> Option<Vec<u8>> {
    let named = named?;
    let plain = !shift && !alt && !control;
    let reports_repeat = phase == Phase::Repeat && mode.contains(TerminalMode::REPORT_EVENT_TYPES);
    if plain && mode.contains(TerminalMode::APP_CURSOR) && !reports_repeat {
        let bytes: &[u8] = match named {
            Named::Up => b"\x1bOA",
            Named::Down => b"\x1bOB",
            Named::Right => b"\x1bOC",
            Named::Left => b"\x1bOD",
            Named::Home => b"\x1bOH",
            Named::End => b"\x1bOF",
            _ => b"",
        };
        if !bytes.is_empty() {
            return Some(bytes.to_vec());
        }
    }
    if mode.contains(TerminalMode::REPORT_ALL_KEYS_AS_ESC) {
        return None;
    }
    if plain && named == Named::Backspace {
        return Some(b"\x7f".to_vec());
    }
    if mode.contains(TerminalMode::DISAMBIGUATE_ESC_CODES) {
        return None;
    }
    let kitty = mode.intersects(TerminalMode::KITTY_KEYBOARD_PROTOCOL);
    let bytes: &[u8] = match (named, shift, alt, control) {
        (Named::F(1), false, false, false) => b"\x1bOP",
        (Named::F(2), false, false, false) => b"\x1bOQ",
        (Named::F(3), false, false, false) => b"\x1bOR",
        (Named::F(4), false, false, false) => b"\x1bOS",
        (Named::Tab, true, false, false) => b"\x1b[Z",
        (Named::Tab, true, true, false) => b"\x1b\x1b[Z",
        (Named::Backspace, true, false, false) => b"\x7f",
        (Named::Backspace, false, true, false) => b"\x1b\x7f",
        (Named::Enter, true, false, false) => b"\x1b\r",
        (Named::Left, false, true, false) if !kitty => b"\x1bb",
        (Named::Right, false, true, false) if !kitty => b"\x1bf",
        _ => return None,
    };
    Some(bytes.to_vec())
}

fn should_build_sequence(
    named: Option<Named>,
    text: Option<&str>,
    mods: u8,
    mode: TerminalMode,
) -> bool {
    if mode.contains(TerminalMode::REPORT_ALL_KEYS_AS_ESC) {
        return true;
    }
    let disambiguate = mode.contains(TerminalMode::DISAMBIGUATE_ESC_CODES)
        && (named == Some(Named::Escape)
            || (mods != 0
                && (mods != SHIFT
                    || matches!(named, Some(Named::Tab | Named::Enter | Named::Backspace)))));
    if disambiguate {
        return true;
    }
    match named {
        Some(named) => !named.has_text(),
        None => text.is_none(),
    }
}

fn build_sequence(
    keystroke: &Key<'_>,
    named: Option<Named>,
    mods: u8,
    mode: TerminalMode,
    phase: Phase,
    meta: bool,
) -> Vec<u8> {
    let kitty_seq = meta
        || mode.intersects(
            TerminalMode::REPORT_ALL_KEYS_AS_ESC
                | TerminalMode::DISAMBIGUATE_ESC_CODES
                | TerminalMode::REPORT_EVENT_TYPES,
        );
    let encode_all = mode.contains(TerminalMode::REPORT_ALL_KEYS_AS_ESC);
    let event_type = mode.contains(TerminalMode::REPORT_EVENT_TYPES) && phase != Phase::Press;
    let associated_text = keystroke.key_char.filter(|text| {
        !meta
            && mode.contains(TerminalMode::REPORT_ASSOCIATED_TEXT)
            && phase != Phase::Release
            && !keystroke.modifiers.control
            && !text.is_empty()
            && !text.chars().any(char::is_control)
    });

    let base = match named {
        Some(named) => named_kitty(named, kitty_seq)
            .or_else(|| named_normal(named, mods, event_type, associated_text.is_some()))
            .or_else(|| named_control(named, kitty_seq || encode_all)),
        None => textual(
            keystroke,
            mods,
            mode,
            kitty_seq,
            encode_all,
            associated_text,
        ),
    };
    let Some((payload, terminator)) = base else {
        return Vec::new();
    };

    let mut sequence = format!("\x1b[{payload}");
    if event_type || mods != 0 || associated_text.is_some() {
        sequence.push_str(&format!(";{}", mods + 1));
    }
    if event_type {
        sequence.push(':');
        sequence.push(match phase {
            Phase::Press => '1',
            Phase::Repeat => '2',
            Phase::Release => '3',
        });
    }
    if let Some(text) = associated_text {
        let codepoints: Vec<String> = text.chars().map(|ch| u32::from(ch).to_string()).collect();
        sequence.push(';');
        sequence.push_str(&codepoints.join(":"));
    }
    sequence.push(terminator);
    sequence.into_bytes()
}

fn named_kitty(named: Named, kitty_seq: bool) -> Option<(String, char)> {
    if !kitty_seq {
        return None;
    }
    match named {
        Named::F(3) => Some(("13".into(), '~')),
        Named::F(n @ 13..=35) => Some(((57376 + u32::from(n - 13)).to_string(), 'u')),
        _ => None,
    }
}

fn named_normal(
    named: Named,
    mods: u8,
    event_type: bool,
    has_text: bool,
) -> Option<(String, char)> {
    let one = if mods == 0 && !event_type && !has_text {
        ""
    } else {
        "1"
    };
    let (base, terminator) = match named {
        Named::PageUp => ("5", '~'),
        Named::PageDown => ("6", '~'),
        Named::Insert => ("2", '~'),
        Named::Delete => ("3", '~'),
        Named::Home => (one, 'H'),
        Named::End => (one, 'F'),
        Named::Left => (one, 'D'),
        Named::Right => (one, 'C'),
        Named::Up => (one, 'A'),
        Named::Down => (one, 'B'),
        Named::F(1) => (one, 'P'),
        Named::F(2) => (one, 'Q'),
        Named::F(3) => (one, 'R'),
        Named::F(4) => (one, 'S'),
        Named::F(n @ 5..=20) => {
            const CODES: [&str; 16] = [
                "15", "17", "18", "19", "20", "21", "23", "24", "25", "26", "28", "29", "31", "32",
                "33", "34",
            ];
            (CODES[usize::from(n - 5)], '~')
        }
        _ => return None,
    };
    Some((base.into(), terminator))
}

fn named_control(named: Named, enabled: bool) -> Option<(String, char)> {
    if !enabled {
        return None;
    }
    let base = match named {
        Named::Tab => "9",
        Named::Enter => "13",
        Named::Escape => "27",
        Named::Space => "32",
        Named::Backspace => "127",
        _ => return None,
    };
    Some((base.into(), 'u'))
}

fn textual(
    keystroke: &Key<'_>,
    mods: u8,
    mode: TerminalMode,
    kitty_seq: bool,
    encode_all: bool,
    associated_text: Option<&str>,
) -> Option<(String, char)> {
    if !kitty_seq {
        return None;
    }
    let mut chars = keystroke.key.chars();
    let (Some(unshifted), None) = (chars.next(), chars.next()) else {
        return encode_all
            .then(|| associated_text.map(|_| ("0".to_string(), 'u')))
            .flatten();
    };
    let shifted = if mods & SHIFT != 0 {
        unshifted.to_uppercase().next().unwrap_or(unshifted)
    } else {
        unshifted
    };
    let unicode = u32::from(unshifted.to_lowercase().next().unwrap_or(unshifted));
    let alternate = u32::from(shifted);
    let payload = if mode.contains(TerminalMode::REPORT_ALTERNATE_KEYS) && alternate != unicode {
        format!("{unicode}:{alternate}")
    } else {
        unicode.to_string()
    };
    Some((payload, 'u'))
}

pub fn paste(text: &str, mode: TerminalMode) -> Vec<u8> {
    if mode.contains(TerminalMode::BRACKETED_PASTE) {
        let mut bytes = b"\x1b[200~".to_vec();
        bytes.extend(text.replace(['\x1b', '\x03'], "").as_bytes());
        bytes.extend(b"\x1b[201~");
        bytes
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

#[derive(Clone, Copy)]
pub enum ShellPathSyntax {
    AnsiC,
    Fish,
}

pub fn paths_for_paste(paths: &[PathBuf], syntax: ShellPathSyntax) -> Option<String> {
    let mut text = String::new();
    for path in paths {
        if matches!(syntax, ShellPathSyntax::Fish) {
            push_fish_path(&mut text, path.as_os_str().as_bytes());
        } else if let Some(path) = path
            .to_str()
            .filter(|path| !path.chars().any(char::is_control))
        {
            for ch in path.chars() {
                if ch.is_ascii() && !is_plain_ascii_path_char(ch) {
                    text.push('\\');
                }
                text.push(ch);
            }
        } else {
            push_ansi_c_quoted_path(&mut text, path.as_os_str().as_bytes());
        }
        text.push(' ');
    }
    (!text.is_empty()).then_some(text)
}

fn push_fish_path(text: &mut String, bytes: &[u8]) {
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            if ch.is_ascii_control() {
                write!(text, "\\x{:02X}", u32::from(ch)).unwrap();
            } else if ch.is_control() {
                write!(text, "\\u{:04X}", u32::from(ch)).unwrap();
            } else {
                if ch.is_ascii() && (!is_plain_ascii_path_char(ch) || matches!(ch, '=' | '%')) {
                    text.push('\\');
                }
                text.push(ch);
            }
        }
        for byte in chunk.invalid() {
            write!(text, "\\X{byte:02X}").unwrap();
        }
    }
}

fn is_plain_ascii_path_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || "_@%+=:,./-".contains(ch)
}

fn push_ansi_c_quoted_path(text: &mut String, bytes: &[u8]) {
    text.push_str("$'");
    let mut after_hex_escape = false;
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            let write_literal = if ch.is_ascii() {
                is_plain_ascii_path_char(ch) && !(after_hex_escape && ch.is_ascii_hexdigit())
            } else {
                !ch.is_control()
            };
            if write_literal {
                text.push(ch);
            } else {
                for byte in ch.encode_utf8(&mut [0; 4]).as_bytes() {
                    write!(text, "\\x{byte:02X}").unwrap();
                }
            }
            after_hex_escape = !write_literal;
        }
        for byte in chunk.invalid() {
            write!(text, "\\x{byte:02X}").unwrap();
            after_hex_escape = true;
        }
    }
    text.push('\'');
}

#[derive(Clone, Copy)]
pub enum ReportedButton {
    Left,
    Middle,
}

pub enum MouseReport {
    Press(ReportedButton),
    Release(ReportedButton),
    Motion(Option<ReportedButton>),
    Wheel { up: bool },
}

pub fn encode_mouse(
    mode: TerminalMode,
    report: MouseReport,
    cell: CellPosition,
    modifiers: Modifiers,
) -> Option<Vec<u8>> {
    let button_code = |button| -> u8 {
        match button {
            ReportedButton::Left => 0,
            ReportedButton::Middle => 1,
        }
    };
    let (mut code, pressed) = match report {
        MouseReport::Press(button) => (button_code(button), true),
        MouseReport::Release(button) => (button_code(button), false),
        MouseReport::Motion(button) => (32 + button.map_or(3, button_code), true),
        MouseReport::Wheel { up } => (if up { 64 } else { 65 }, true),
    };
    if modifiers.shift {
        code += 4;
    }
    if modifiers.alt {
        code += 8;
    }
    if modifiers.control {
        code += 16;
    }
    let (row, col) = (cell.row + 1, cell.col + 1);
    let bytes = if mode.contains(TerminalMode::SGR_MOUSE) {
        format!(
            "\x1b[<{code};{col};{row}{}",
            if pressed { 'M' } else { 'm' }
        )
        .into_bytes()
    } else {
        let code = if pressed { code } else { 3 + (code & !3) };
        let values = [u16::from(code), col, row].map(|value| value + 32);
        let mut bytes = b"\x1b[M".to_vec();
        if mode.contains(TerminalMode::UTF8_MOUSE) {
            for value in values {
                let ch = char::from_u32(u32::from(value)).filter(|_| value < 2048)?;
                let mut encoded = [0; 4];
                bytes.extend_from_slice(ch.encode_utf8(&mut encoded).as_bytes());
            }
        } else {
            for value in values {
                let Ok(byte) = u8::try_from(value) else {
                    return None;
                };
                bytes.push(byte);
            }
        }
        bytes
    };
    Some(bytes)
}

pub fn alternate_scroll(count: i32, mode: TerminalMode) -> Vec<u8> {
    let arrow: &[u8] = match (count > 0, mode.contains(TerminalMode::APP_CURSOR)) {
        (true, true) => b"\x1bOA",
        (true, false) => b"\x1b[A",
        (false, true) => b"\x1bOB",
        (false, false) => b"\x1b[B",
    };
    arrow.repeat(count.unsigned_abs() as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_cursor_keys_report_repeat_events() {
        let mode = TerminalMode::APP_CURSOR | TerminalMode::REPORT_EVENT_TYPES;
        for (name, suffix) in [
            ("up", 'A'),
            ("down", 'B'),
            ("right", 'C'),
            ("left", 'D'),
            ("home", 'H'),
            ("end", 'F'),
        ] {
            let key = Key {
                key: name,
                key_char: None,
                modifiers: Modifiers::default(),
            };
            assert_eq!(
                encode(&key, Phase::Repeat, mode, false),
                Some(format!("\x1b[1;1:2{suffix}").into_bytes())
            );
            assert_eq!(
                encode(&key, Phase::Press, mode, false),
                Some(format!("\x1bO{suffix}").into_bytes())
            );
            assert_eq!(
                encode(&key, Phase::Repeat, TerminalMode::APP_CURSOR, false),
                Some(format!("\x1bO{suffix}").into_bytes())
            );
        }
    }
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    fn key<'a>(key: &'a str, key_char: Option<&'a str>, modifiers: Modifiers) -> Key<'a> {
        Key {
            key,
            key_char,
            modifiers,
        }
    }

    fn press(keystroke: &Key<'_>, mode: TerminalMode) -> Option<Vec<u8>> {
        encode(keystroke, Phase::Press, mode, false)
    }

    const NONE: Modifiers = Modifiers {
        control: false,
        alt: false,
        shift: false,
        platform: false,
        function: false,
    };
    const SHIFTED: Modifiers = Modifiers {
        shift: true,
        ..NONE
    };
    const CTRL: Modifiers = Modifiers {
        control: true,
        ..NONE
    };
    const OPT: Modifiers = Modifiers { alt: true, ..NONE };
    const CMD: Modifiers = Modifiers {
        platform: true,
        ..NONE
    };
    const OPT_SHIFT: Modifiers = Modifiers { shift: true, ..OPT };
    const OPT_CTRL: Modifiers = Modifiers {
        control: true,
        ..OPT
    };

    #[test]
    fn option_as_meta_encodes_keys_without_composed_text() {
        for (keystroke, legacy, kitty, is_text) in [
            (key("b", Some("∫"), OPT), "\x1bb", "\x1b[98;3u", true),
            (key("b", Some("ı"), OPT_SHIFT), "\x1bB", "\x1b[98;4u", true),
            (key(".", Some("≥"), OPT), "\x1b.", "\x1b[46;3u", true),
            (key("1", Some("¡"), OPT), "\x1b1", "\x1b[49;3u", true),
            (key("enter", Some("\n"), OPT), "\x1b\r", "\x1b[13;3u", true),
            (key("space", Some(" "), OPT), "\x1b ", "\x1b[32;3u", true),
            (key("tab", Some("\t"), OPT), "\x1b\t", "\x1b[9;3u", true),
            (key("escape", None, OPT), "\x1b\x1b", "\x1b[27;3u", true),
            (key("backspace", None, OPT), "\x1b\x7f", "\x1b[127;3u", true),
            (key("c", None, OPT_CTRL), "\x1b\x03", "\x1b[99;7u", true),
            (key("left", None, OPT), "\x1bb", "\x1b[1;3D", false),
            (key("right", None, OPT), "\x1bf", "\x1b[1;3C", false),
            (
                key("up", None, OPT_SHIFT),
                "\x1b\x1b[1;2A",
                "\x1b[1;4A",
                false,
            ),
        ] {
            for (mode, expected) in [
                (TerminalMode::empty(), legacy),
                (TerminalMode::DISAMBIGUATE_ESC_CODES, kitty),
                (
                    TerminalMode::REPORT_EVENT_TYPES,
                    if is_text { legacy } else { kitty },
                ),
                (
                    TerminalMode::REPORT_ALTERNATE_KEYS,
                    if is_text { legacy } else { kitty },
                ),
                (TerminalMode::REPORT_ALL_KEYS_AS_ESC, kitty),
                (
                    TerminalMode::REPORT_ALL_KEYS_AS_ESC | TerminalMode::REPORT_ASSOCIATED_TEXT,
                    kitty,
                ),
            ] {
                assert_eq!(
                    encode(&keystroke, Phase::Press, mode, true).as_deref(),
                    Some(expected.as_bytes()),
                    "{keystroke:?}, {mode:?}",
                );
            }
        }

        let events = TerminalMode::REPORT_EVENT_TYPES;
        let b = key("b", Some("ㅠ"), OPT);
        assert_eq!(encode(&b, Phase::Repeat, events, true).unwrap(), b"\x1bb");
        assert_eq!(encode(&b, Phase::Release, events, true), None);
        let events = events | TerminalMode::DISAMBIGUATE_ESC_CODES;
        assert_eq!(
            encode(&b, Phase::Repeat, events, true).unwrap(),
            b"\x1b[98;3:2u"
        );
        assert_eq!(
            encode(
                &key("b", None, Modifiers { alt: true, ..CMD }),
                Phase::Press,
                events,
                true,
            ),
            None
        );
    }

    #[test]
    fn enter_tab_and_backspace_releases_require_all_keys() {
        for (name, key_char, code, plain_repeat, meta_repeat) in [
            ("enter", Some("\n"), 13, "\r", "\x1b\r"),
            ("tab", Some("\t"), 9, "\t", "\x1b\t"),
            ("backspace", None, 127, "\x7f", "\x1b\x7f"),
        ] {
            for (modifiers, repeat, disambiguated_repeat, modifier_code) in [
                (NONE, plain_repeat, plain_repeat.to_string(), 1),
                (OPT, meta_repeat, format!("\x1b[{code};3:2u"), 3),
            ] {
                let keystroke = key(name, key_char, modifiers);
                let events = TerminalMode::REPORT_EVENT_TYPES;
                assert_eq!(encode(&keystroke, Phase::Release, events, true), None);
                assert_eq!(
                    encode(&keystroke, Phase::Repeat, events, true).unwrap(),
                    repeat.as_bytes()
                );

                let disambiguate_events = events | TerminalMode::DISAMBIGUATE_ESC_CODES;
                assert_eq!(
                    encode(&keystroke, Phase::Release, disambiguate_events, true),
                    None
                );
                assert_eq!(
                    encode(&keystroke, Phase::Repeat, disambiguate_events, true).unwrap(),
                    disambiguated_repeat.as_bytes(),
                );

                let all_events = events | TerminalMode::REPORT_ALL_KEYS_AS_ESC;
                for (phase, event_code) in [(Phase::Repeat, 2), (Phase::Release, 3)] {
                    assert_eq!(
                        encode(&keystroke, phase, all_events, true).unwrap(),
                        format!("\x1b[{code};{modifier_code}:{event_code}u").as_bytes(),
                    );
                }
            }
        }
    }

    #[test]
    fn meta_press_availability_matches_encoding_in_legacy_and_kitty_modes() {
        use TerminalMode as Mode;

        for (keystroke, expected) in [
            (key("f", None, OPT), MetaPressEncoding::Always),
            (key("c", None, OPT_CTRL), MetaPressEncoding::Always),
            (key("f20", None, OPT), MetaPressEncoding::Always),
            (key("backspace", None, OPT), MetaPressEncoding::Always),
            (
                key("f21", None, OPT),
                MetaPressEncoding::WithMode(Mode::KITTY_KEYBOARD_PROTOCOL),
            ),
            (
                key("9", None, OPT_CTRL),
                MetaPressEncoding::WithMode(
                    Mode::DISAMBIGUATE_ESC_CODES | Mode::REPORT_ALL_KEYS_AS_ESC,
                ),
            ),
            (key("unknown", None, OPT), MetaPressEncoding::Never),
        ] {
            assert_eq!(meta_press_encoding(&keystroke), expected);
            for mode in [
                Mode::empty(),
                Mode::APP_CURSOR,
                Mode::DISAMBIGUATE_ESC_CODES,
                Mode::REPORT_EVENT_TYPES,
                Mode::REPORT_ALTERNATE_KEYS,
                Mode::REPORT_ALL_KEYS_AS_ESC,
                Mode::REPORT_ASSOCIATED_TEXT,
                Mode::KITTY_KEYBOARD_PROTOCOL,
            ] {
                let available = match expected {
                    MetaPressEncoding::Always => true,
                    MetaPressEncoding::WithMode(flags) => mode.intersects(flags),
                    MetaPressEncoding::Never => false,
                };
                for phase in [Phase::Press, Phase::Repeat] {
                    assert_eq!(
                        encode(&keystroke, phase, mode, true).is_some(),
                        available,
                        "{keystroke:?}, {phase:?}, {mode:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn plain_text_goes_to_text_input() {
        let empty = TerminalMode::empty();
        assert_eq!(press(&key("a", Some("a"), NONE), empty), None);
        assert_eq!(press(&key("a", Some("A"), SHIFTED), empty), None);
        assert_eq!(press(&key("a", Some("å"), OPT), empty), None);
        assert_eq!(press(&key("c", None, CMD), empty), None);
        let kitty = TerminalMode::DISAMBIGUATE_ESC_CODES;
        assert_eq!(press(&key("a", Some("a"), NONE), kitty), None);
        assert_eq!(press(&key("a", Some("A"), SHIFTED), kitty), None);
    }

    #[test]
    fn legacy_control_and_navigation() {
        let empty = TerminalMode::empty();
        assert_eq!(press(&key("c", None, CTRL), empty).unwrap(), b"\x03");
        assert_eq!(press(&key("space", Some(" "), CTRL), empty).unwrap(), b"\0");
        assert_eq!(
            press(&key("enter", Some("\n"), NONE), empty).unwrap(),
            b"\r"
        );
        assert_eq!(
            press(&key("enter", Some("\n"), SHIFTED), empty).unwrap(),
            b"\x1b\r"
        );
        assert_eq!(
            press(&key("backspace", None, NONE), empty).unwrap(),
            b"\x7f"
        );
        assert_eq!(
            press(&key("backspace", None, OPT), empty).unwrap(),
            b"\x1b\x7f"
        );
        assert_eq!(
            press(&key("tab", Some("\t"), SHIFTED), empty).unwrap(),
            b"\x1b[Z"
        );
        assert_eq!(press(&key("escape", None, NONE), empty).unwrap(), b"\x1b");
        assert_eq!(press(&key("up", None, NONE), empty).unwrap(), b"\x1b[A");
        assert_eq!(
            press(&key("up", None, NONE), TerminalMode::APP_CURSOR).unwrap(),
            b"\x1bOA"
        );
        assert_eq!(press(&key("left", None, OPT), empty).unwrap(), b"\x1bb");
        assert_eq!(press(&key("right", None, OPT), empty).unwrap(), b"\x1bf");
        assert_eq!(
            press(
                &key("left", None, OPT),
                TerminalMode::DISAMBIGUATE_ESC_CODES
            )
            .unwrap(),
            b"\x1b[1;3D"
        );
        let events = TerminalMode::REPORT_EVENT_TYPES;
        assert_eq!(
            press(&key("left", None, OPT), events).unwrap(),
            b"\x1b[1;3D"
        );
        assert_eq!(
            encode(&key("left", None, OPT), Phase::Release, events, false).unwrap(),
            b"\x1b[1;3:3D"
        );
        assert_eq!(
            press(&key("right", None, CTRL), empty).unwrap(),
            b"\x1b[1;5C"
        );
        assert_eq!(press(&key("f1", None, NONE), empty).unwrap(), b"\x1bOP");
        assert_eq!(press(&key("f5", None, NONE), empty).unwrap(), b"\x1b[15~");
        assert_eq!(
            press(&key("delete", None, NONE), empty).unwrap(),
            b"\x1b[3~"
        );
        assert_eq!(
            press(&key("pageup", None, NONE), empty).unwrap(),
            b"\x1b[5~"
        );
    }

    #[test]
    fn kitty_copy_encodes_super_and_reports_release_only_when_requested() {
        let kitty = TerminalMode::DISAMBIGUATE_ESC_CODES;
        assert_eq!(
            encode_copy(Phase::Press, kitty).as_deref(),
            Some(b"\x1b[99;9u".as_slice())
        );
        assert_eq!(encode_copy(Phase::Release, kitty), None);
        assert_eq!(
            encode_copy(Phase::Press, TerminalMode::REPORT_ALL_KEYS_AS_ESC).as_deref(),
            Some(b"\x1b[99;9u".as_slice())
        );
        assert_eq!(
            encode_copy(Phase::Release, kitty | TerminalMode::REPORT_EVENT_TYPES).as_deref(),
            Some(b"\x1b[99;9:3u".as_slice())
        );
    }

    #[test]
    fn kitty_disambiguation() {
        let kitty = TerminalMode::DISAMBIGUATE_ESC_CODES;
        assert_eq!(
            press(&key("enter", Some("\n"), SHIFTED), kitty).unwrap(),
            b"\x1b[13;2u"
        );
        assert_eq!(
            press(&key("enter", Some("\n"), NONE), kitty).unwrap(),
            b"\r"
        );
        assert_eq!(
            press(&key("escape", None, NONE), kitty).unwrap(),
            b"\x1b[27u"
        );
        assert_eq!(press(&key("c", None, CTRL), kitty).unwrap(), b"\x1b[99;5u");
        assert_eq!(
            press(&key("backspace", None, NONE), kitty).unwrap(),
            b"\x7f"
        );
        assert_eq!(
            press(&key("backspace", None, CTRL), kitty).unwrap(),
            b"\x1b[127;5u"
        );
        assert_eq!(
            press(&key("tab", Some("\t"), SHIFTED), kitty).unwrap(),
            b"\x1b[9;2u"
        );
        assert_eq!(press(&key("f1", None, NONE), kitty).unwrap(), b"\x1b[P");
        assert_eq!(press(&key("f3", None, NONE), kitty).unwrap(), b"\x1b[13~");
        assert_eq!(
            press(&key("up", None, NONE), kitty | TerminalMode::APP_CURSOR).unwrap(),
            b"\x1bOA"
        );
        let ctrl_shift = Modifiers {
            control: true,
            shift: true,
            ..NONE
        };
        assert_eq!(
            press(&key("a", None, ctrl_shift), kitty).unwrap(),
            b"\x1b[97;6u"
        );
        assert_eq!(
            press(
                &key("a", None, ctrl_shift),
                kitty | TerminalMode::REPORT_ALTERNATE_KEYS
            )
            .unwrap(),
            b"\x1b[97:65;6u"
        );
    }

    #[test]
    fn kitty_event_types_and_all_keys() {
        let events = TerminalMode::DISAMBIGUATE_ESC_CODES | TerminalMode::REPORT_EVENT_TYPES;
        let up = key("up", None, CTRL);
        assert_eq!(
            encode(&up, Phase::Repeat, events | TerminalMode::APP_CURSOR, false).unwrap(),
            b"\x1b[1;5:2A"
        );
        assert_eq!(
            encode(&key("a", Some("a"), NONE), Phase::Release, events, false).unwrap(),
            b"\x1b[97;1:3u"
        );
        assert_eq!(
            encode(
                &key("enter", Some("\n"), NONE),
                Phase::Release,
                events,
                false
            ),
            None
        );
        assert_eq!(
            encode(
                &key("a", Some("a"), NONE),
                Phase::Release,
                TerminalMode::DISAMBIGUATE_ESC_CODES,
                false,
            ),
            None
        );
        let all = TerminalMode::REPORT_ALL_KEYS_AS_ESC | TerminalMode::DISAMBIGUATE_ESC_CODES;
        assert_eq!(press(&key("a", Some("a"), NONE), all).unwrap(), b"\x1b[97u");
        assert_eq!(
            press(&key("enter", Some("\n"), NONE), all).unwrap(),
            b"\x1b[13u"
        );
        assert_eq!(
            press(
                &key("a", Some("a"), NONE),
                all | TerminalMode::REPORT_ASSOCIATED_TEXT
            )
            .unwrap(),
            b"\x1b[97;1;97u"
        );
    }

    #[test]
    fn paste_respects_bracketed_mode() {
        assert_eq!(paste("a\r\nb\nc", TerminalMode::empty()), b"a\rb\rc");
        assert_eq!(
            paste("x\x1b[201~y", TerminalMode::BRACKETED_PASTE),
            b"\x1b[200~x[201~y\x1b[201~"
        );
    }

    #[test]
    fn paths_are_escaped_as_shell_words() {
        for (path, expected) in [
            ("/tmp/Az09_@%+=:,./-", "/tmp/Az09_@%+=:,./- "),
            ("/tmp/two words", r"/tmp/two\ words "),
            (
                "/tmp/'\"$`()&;#!*~\\",
                r#"/tmp/\'\"\$\`\(\)\&\;\#\!\*\~\\ "#,
            ),
            ("/tmp/한글\u{202f}파일", "/tmp/한글\u{202f}파일 "),
        ] {
            assert_eq!(
                paths_for_paste(&[path.into()], ShellPathSyntax::AnsiC).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn paths_with_control_characters_or_invalid_utf8_use_ansi_c_quotes() {
        for (path, expected) in [
            ("/tmp/tab\tname".into(), r"$'/tmp/tab\x09name' "),
            ("/tmp/line\nbreak".into(), r"$'/tmp/line\x0A\x62reak' "),
            ("/tmp/delete\u{7f}".into(), r"$'/tmp/delete\x7F' "),
            ("/tmp/control\u{9f}".into(), r"$'/tmp/control\xC2\x9F' "),
            (
                PathBuf::from(OsString::from_vec(
                    b"/tmp/\xe2\x82\xff\xc3\xa9\xffF".to_vec(),
                )),
                r"$'/tmp/\xE2\x82\xFFé\xFF\x46' ",
            ),
            (
                "/tmp/한\t $(printf EXPANDED)`;&|<>\"'\\!*~#글".into(),
                concat!(
                    r"$'/tmp/한\x09\x20\x24\x28printf\x20\x45XPANDED\x29",
                    r"\x60\x3B\x26\x7C\x3C\x3E\x22\x27\x5C\x21\x2A\x7E\x23글' ",
                ),
            ),
        ] {
            assert_eq!(
                paths_for_paste(&[path], ShellPathSyntax::AnsiC).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn fish_paths_escape_control_characters_and_invalid_utf8_as_single_words() {
        let paths = [
            PathBuf::from("/tmp/a\nb ${c}"),
            PathBuf::from(OsString::from_vec(
                b"/tmp/\xe2\x82\xff\xc3\xa9\xffF".to_vec(),
            )),
            PathBuf::from("/tmp/한\u{009f}F\t글"),
        ];
        assert_eq!(
            paths_for_paste(&paths, ShellPathSyntax::Fish).as_deref(),
            Some(concat!(
                r"/tmp/a\x0Ab\ \$\{c\} ",
                r"/tmp/\XE2\X82\XFFé\XFFF ",
                r"/tmp/한\u009FF\x09글 "
            )),
        );
    }

    #[test]
    fn ansi_c_quoted_paths_delimit_hex_escapes() {
        for (path, expected) in [
            ("/tmp/t\tFz", r"$'/tmp/t\x09\x46z' "),
            ("/tmp/t\tdead", r"$'/tmp/t\x09\x64\x65\x61\x64' "),
            ("/tmp/t\tz", r"$'/tmp/t\x09z' "),
            ("/tmp/A0\téF", r"$'/tmp/A0\x09éF' "),
        ] {
            assert_eq!(
                paths_for_paste(&[path.into()], ShellPathSyntax::AnsiC).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn mixed_paths_keep_their_order() {
        assert_eq!(paths_for_paste(&[], ShellPathSyntax::AnsiC), None);
        let paths = [
            "/tmp/one".into(),
            "/tmp/line\nbreak".into(),
            "/tmp/two words".into(),
        ];
        assert_eq!(
            paths_for_paste(&paths, ShellPathSyntax::AnsiC).as_deref(),
            Some(r"/tmp/one $'/tmp/line\x0A\x62reak' /tmp/two\ words ")
        );
    }
}
