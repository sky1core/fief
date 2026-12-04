use alacritty_terminal::{
    grid::{Dimensions, GridCell},
    index::{Column, Line},
    term::{Term, TermMode, cell::Flags},
    vte::ansi::{self, Handler},
};
use std::path::PathBuf;
use unicode_width::UnicodeWidthChar;

use super::{Listener, TermSize};

pub(super) struct LineIndex {
    pub(super) cwd: Option<PathBuf>,
    top: i64,
    change: i64,
    scroll_top: usize,
    scroll_end: usize,
    primary_cutoff: Option<SuspendedCutoff>,
}

struct SuspendedCutoff {
    row: i64,
    cursor_row: usize,
    history_size: usize,
    reset_on_restore: bool,
}

impl LineIndex {
    pub(super) fn new(rows: u16) -> Self {
        Self {
            cwd: None,
            top: 0,
            change: 0,
            scroll_top: 0,
            scroll_end: usize::from(rows),
            primary_cutoff: None,
        }
    }

    pub(super) fn set_cwd(&mut self, term: &Term<Listener>, cwd: Option<PathBuf>) -> bool {
        if self.cwd == cwd {
            return false;
        }
        self.cwd = cwd;
        self.change = last_written_line(term);
        if let Some(primary) = &mut self.primary_cutoff {
            primary.reset_on_restore = true;
        } else {
            self.change += self.top;
        }
        true
    }

    pub(super) fn change_in_grid(&self, term: &Term<Listener>) -> u32 {
        if term.mode().contains(TermMode::ALT_SCREEN) {
            self.change.max(0) as u32
        } else {
            (self.change - self.top + term.history_size() as i64).max(0) as u32
        }
    }

    pub(super) fn scroll(&mut self, count: usize) {
        self.top += count as i64;
    }

    pub(super) fn resize(
        &mut self,
        term: &mut Term<Listener>,
        size: TermSize,
        history_limit: usize,
    ) {
        let new_rows = size.screen_lines();
        let old_rows = term.screen_lines();
        let width_changed = size.columns() != term.columns();
        if !width_changed && new_rows == old_rows {
            return;
        }
        let alt = term.mode().contains(TermMode::ALT_SCREEN);
        let shrink_scroll = (term.grid().cursor.point.line.0 as usize + 1).saturating_sub(new_rows);
        if !alt {
            if new_rows > old_rows {
                self.top -= term.history_size().min(new_rows - old_rows) as i64;
            } else {
                self.scroll(shrink_scroll);
            }
        } else {
            self.change = (self.change - shrink_scroll as i64).max(0);
            if let Some(primary) = &mut self.primary_cutoff {
                if width_changed {
                    primary.reset_on_restore = true;
                } else if new_rows > old_rows {
                    let pulled = primary.history_size.min(new_rows - old_rows);
                    primary.row += pulled as i64;
                    primary.cursor_row += pulled;
                    primary.history_size -= pulled;
                } else if new_rows < old_rows {
                    let scrolled = (primary.cursor_row + 1).saturating_sub(new_rows);
                    primary.row = (primary.row - scrolled as i64).min(new_rows as i64);
                    primary.cursor_row -= scrolled;
                    primary.history_size = (primary.history_size + scrolled).min(history_limit);
                }
            }
        }
        term.resize(size);
        if width_changed {
            self.change = last_written_line(term);
            if !alt {
                self.change += self.top;
            }
        }
        self.scroll_top = 0;
        self.scroll_end = new_rows;
    }
}

fn last_written_line(term: &Term<Listener>) -> i64 {
    (0..term.screen_lines() as i32)
        .rev()
        .find(|&row| {
            term.grid()[Line(row)][..]
                .iter()
                .any(|cell| !cell.is_empty())
        })
        .map_or(0, |row| i64::from(row) + 1)
}

pub(super) struct IndexedTerm<'a> {
    pub(super) term: &'a mut Term<Listener>,
    pub(super) index: &'a mut LineIndex,
    pub(super) damage: &'a mut crate::frame::Damage,
    pub(super) frame_changed: &'a mut bool,
    pub(super) input_line: Option<Line>,
}

impl IndexedTerm<'_> {
    fn change_frame(&mut self) {
        *self.frame_changed = true;
    }

    fn change_rows(&mut self) {
        self.damage.track_term();
        self.change_frame();
    }

    fn change_private_mode(&mut self, mode: ansi::PrivateMode) {
        use ansi::{NamedPrivateMode as Mode, PrivateMode};
        match mode {
            PrivateMode::Named(Mode::SwapScreenAndSetRestoreCursor | Mode::ColumnMode) => {
                self.change_rows();
            }
            PrivateMode::Named(Mode::SyncUpdate) | PrivateMode::Unknown(_) => {}
            PrivateMode::Named(_) => self.change_frame(),
        }
    }

    fn count_scroll_up(&mut self, origin: usize, count: usize) {
        if origin != 0 {
            return;
        }
        let count = count.min(self.index.scroll_end);
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            if self.index.change <= self.index.scroll_end as i64 {
                self.index.change = (self.index.change - count as i64).max(0);
            }
        } else {
            if self.index.change > self.index.top + self.index.scroll_end as i64 {
                self.index.change += count as i64;
            }
            self.index.scroll(count);
        }
    }

    fn count_linefeed(&mut self) {
        if self.term.grid().cursor.point.line.0 as usize + 1 == self.index.scroll_end {
            self.count_scroll_up(self.index.scroll_top, 1);
        }
    }

    fn extend_cutoff_after_scroll_down(&mut self, origin: usize, count: usize) {
        let top = if self.term.mode().contains(TermMode::ALT_SCREEN) {
            0
        } else {
            self.index.top
        };
        let cutoff = self.index.change - top;
        if cutoff > origin as i64 && cutoff < self.index.scroll_end as i64 {
            self.index.change = top + (cutoff + count as i64).min(self.index.scroll_end as i64);
        }
    }
}

macro_rules! forward {
    ($($method:ident($($arg:ident: $ty:ty),*) $(=> $change:ident)?;)*) => {
        $(fn $method(&mut self, $($arg: $ty),*) {
            $(self.$change();)?
            self.term.$method($($arg),*);
        })*
    };
}

impl Handler for IndexedTerm<'_> {
    fn input(&mut self, ch: char) {
        let grid = self.term.grid();
        let cursor = &grid.cursor;
        let line = cursor.point.line;
        if self.input_line != Some(line) {
            self.damage.track_row(line);
            self.input_line = Some(line);
            *self.frame_changed = true;
        }
        if cursor.point.column.0 <= 1
            && line > grid.topmost_line()
            && grid[line - 1i32][Column(grid.columns() - 1)]
                .flags
                .contains(Flags::LEADING_WIDE_CHAR_SPACER)
        {
            self.damage.track_row(line - 1i32);
        }
        if cursor.point.line.0 as usize + 1 == self.index.scroll_end
            && self.term.mode().contains(TermMode::LINE_WRAP)
            && (cursor.input_needs_wrap || cursor.point.column.0 + 1 == self.term.columns())
            && let Some(width) = ch.width()
            && width > 0
            && (cursor.input_needs_wrap || width == 2)
        {
            self.count_scroll_up(self.index.scroll_top, 1);
        }
        self.term.input(ch);
        let current = self.term.grid().cursor.point.line;
        if current != line {
            self.damage.track_row(current);
            self.input_line = Some(current);
        }
    }

    fn linefeed(&mut self) {
        self.change_rows();
        self.count_linefeed();
        self.term.linefeed();
    }

    fn newline(&mut self) {
        self.change_rows();
        self.count_linefeed();
        self.term.newline();
    }

    fn put_tab(&mut self, count: u16) {
        self.damage.track_row(self.term.grid().cursor.point.line);
        self.change_rows();
        if self.term.grid().cursor.input_needs_wrap
            && self.term.mode().contains(TermMode::LINE_WRAP)
        {
            self.count_linefeed();
        }
        self.term.put_tab(count);
    }

    fn scroll_up(&mut self, lines: usize) {
        self.change_rows();
        self.count_scroll_up(self.index.scroll_top, lines);
        self.term.scroll_up(lines);
    }

    fn scroll_down(&mut self, lines: usize) {
        self.change_rows();
        self.extend_cutoff_after_scroll_down(self.index.scroll_top, lines);
        self.term.scroll_down(lines);
    }

    fn reverse_index(&mut self) {
        self.change_rows();
        if self.term.grid().cursor.point.line.0 as usize == self.index.scroll_top {
            self.extend_cutoff_after_scroll_down(self.index.scroll_top, 1);
        }
        self.term.reverse_index();
    }

    fn insert_blank_lines(&mut self, lines: usize) {
        self.change_rows();
        let origin = self.term.grid().cursor.point.line.0 as usize;
        if origin >= self.index.scroll_top {
            self.extend_cutoff_after_scroll_down(origin, lines);
        }
        self.term.insert_blank_lines(lines);
    }

    fn delete_lines(&mut self, lines: usize) {
        self.change_rows();
        if self.term.grid().cursor.point.line == Line(0) && self.index.scroll_top == 0 {
            self.count_scroll_up(0, lines);
        }
        self.term.delete_lines(lines);
    }

    fn clear_screen(&mut self, mode: ansi::ClearMode) {
        self.change_rows();
        if matches!(mode, ansi::ClearMode::All) {
            if self.term.mode().contains(TermMode::ALT_SCREEN) {
                self.index.change = 0;
            } else {
                self.index.scroll(last_written_line(self.term) as usize);
            }
        }
        self.term.clear_screen(mode);
    }

    fn reset_state(&mut self) {
        self.change_rows();
        self.term.reset_state();
        self.index.primary_cutoff = None;
        self.index.change = self.index.top;
        self.index.scroll_top = 0;
        self.index.scroll_end = self.term.screen_lines();
    }

    fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>) {
        self.change_rows();
        let rows = self.term.screen_lines();
        let end = bottom.unwrap_or(rows);
        if top < end {
            self.index.scroll_top = (top - 1).min(rows);
            self.index.scroll_end = end.min(rows);
        }
        self.term.set_scrolling_region(top, bottom);
    }

    fn set_private_mode(&mut self, mode: ansi::PrivateMode) {
        self.change_private_mode(mode);
        if mode == ansi::NamedPrivateMode::SwapScreenAndSetRestoreCursor.into()
            && !self.term.mode().contains(TermMode::ALT_SCREEN)
        {
            self.index.primary_cutoff = Some(SuspendedCutoff {
                row: self.index.change - self.index.top,
                cursor_row: self.term.grid().cursor.point.line.0 as usize,
                history_size: self.term.history_size(),
                reset_on_restore: false,
            });
            self.index.change = 0;
        }
        self.term.set_private_mode(mode);
        if mode == ansi::NamedPrivateMode::ColumnMode.into() {
            self.index.scroll_top = 0;
            self.index.scroll_end = self.term.screen_lines();
        }
    }

    fn unset_private_mode(&mut self, mode: ansi::PrivateMode) {
        self.change_private_mode(mode);
        self.term.unset_private_mode(mode);
        if mode == ansi::NamedPrivateMode::SwapScreenAndSetRestoreCursor.into()
            && let Some(primary) = self.index.primary_cutoff.take()
        {
            let cutoff = if primary.reset_on_restore {
                last_written_line(self.term)
            } else {
                primary.row
            };
            self.index.change = self.index.top + cutoff;
        }
        if mode == ansi::NamedPrivateMode::ColumnMode.into() {
            self.index.scroll_top = 0;
            self.index.scroll_end = self.term.screen_lines();
        }
    }

    forward! {
        set_title(title: Option<String>);
        set_cursor_style(style: Option<ansi::CursorStyle>) => change_frame;
        set_cursor_shape(shape: ansi::CursorShape) => change_frame;
        goto(line: i32, col: usize) => change_frame;
        goto_line(line: i32) => change_frame;
        goto_col(col: usize) => change_frame;
        insert_blank(count: usize) => change_rows;
        move_up(count: usize) => change_frame;
        move_down(count: usize) => change_frame;
        identify_terminal(intermediate: Option<char>);
        device_status(status: usize);
        move_forward(count: usize) => change_frame;
        move_backward(count: usize) => change_frame;
        move_down_and_cr(count: usize) => change_frame;
        move_up_and_cr(count: usize) => change_frame;
        backspace() => change_frame;
        carriage_return() => change_frame;
        bell();
        substitute();
        set_horizontal_tabstop();
        erase_chars(count: usize) => change_rows;
        delete_chars(count: usize) => change_rows;
        move_backward_tabs(count: u16) => change_frame;
        move_forward_tabs(count: u16) => change_frame;
        save_cursor_position();
        restore_cursor_position() => change_frame;
        clear_line(mode: ansi::LineClearMode) => change_rows;
        clear_tabs(mode: ansi::TabulationClearMode);
        set_tabs(interval: u16);
        terminal_attribute(attr: ansi::Attr);
        set_mode(mode: ansi::Mode) => change_frame;
        unset_mode(mode: ansi::Mode) => change_frame;
        report_mode(mode: ansi::Mode);
        report_private_mode(mode: ansi::PrivateMode);
        set_keypad_application_mode() => change_frame;
        unset_keypad_application_mode() => change_frame;
        set_active_charset(index: ansi::CharsetIndex);
        configure_charset(index: ansi::CharsetIndex, charset: ansi::StandardCharset);
        set_color(index: usize, color: ansi::Rgb) => change_rows;
        dynamic_color_sequence(prefix: String, index: usize, terminator: &str);
        reset_color(index: usize) => change_rows;
        clipboard_store(clipboard: u8, data: &[u8]);
        clipboard_load(clipboard: u8, terminator: &str);
        decaln() => change_rows;
        push_title();
        pop_title();
        text_area_size_pixels();
        text_area_size_chars();
        set_hyperlink(link: Option<ansi::Hyperlink>);
        set_mouse_cursor_icon(icon: ansi::cursor_icon::CursorIcon);
        report_keyboard_mode();
        push_keyboard_mode(mode: ansi::KeyboardModes) => change_frame;
        pop_keyboard_modes(count: u16) => change_frame;
        set_keyboard_mode(mode: ansi::KeyboardModes, behavior: ansi::KeyboardModesApplyBehavior) => change_frame;
        set_modify_other_keys(mode: ansi::ModifyOtherKeys);
        report_modify_other_keys();
        set_scp(path: ansi::ScpCharPath, update: ansi::ScpUpdateMode);
    }
}
