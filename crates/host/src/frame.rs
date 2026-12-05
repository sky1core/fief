use crate::theme::{TerminalPalette, dim_color, ensure_text_contrast, is_theme_text_color};
use alacritty_terminal::{
    grid::{Dimensions, Row as GridRow},
    index::Line,
    selection::SelectionRange,
    term::{
        Term, TermDamage, TermMode,
        cell::{Cell as TermCell, Flags},
        color::Colors,
    },
    vte::ansi::{Color, CursorShape as TermCursorShape, NamedColor},
};
use fief_core::{
    protocol::{
        Cell, Cursor, CursorShape, Frame, FrameLine, Hyperlink, LineWrap, MAX_LINK_BYTES,
        SelectionSpan, SessionId, Style, TerminalMode, style_flags,
    },
    theme::Theme,
};
use std::{
    collections::{HashMap, hash_map::Entry},
    mem,
    path::PathBuf,
};

const MAX_STYLES: usize = u16::MAX as usize + 1;
const MAX_ADJUSTED_TEXT_COLORS: usize = 1024;

const STYLE_FLAGS: [(Flags, u16); 10] = [
    (Flags::BOLD, style_flags::BOLD),
    (Flags::ITALIC, style_flags::ITALIC),
    (Flags::DIM, style_flags::DIM),
    (Flags::UNDERLINE, style_flags::UNDERLINE),
    (Flags::DOUBLE_UNDERLINE, style_flags::DOUBLE_UNDERLINE),
    (Flags::UNDERCURL, style_flags::UNDERCURL),
    (Flags::DOTTED_UNDERLINE, style_flags::DOTTED_UNDERLINE),
    (Flags::DASHED_UNDERLINE, style_flags::DASHED_UNDERLINE),
    (Flags::STRIKEOUT, style_flags::STRIKEOUT),
    (Flags::HIDDEN, style_flags::HIDDEN),
];

/// One viewport row; `cells[i].style` indexes the row's own `styles`.
#[derive(Default, PartialEq)]
struct Row {
    wrap: LineWrap,
    cells: Vec<Cell>,
    styles: Vec<Style>,
    zerowidth: Vec<(u16, String)>,
    links: Vec<Hyperlink>,
}

#[derive(Default)]
struct RowScratch {
    row: Row,
    styles: HashMap<Style, u16>,
    adjusted_text_colors: HashMap<(u32, u32), u32>,
}

#[derive(Default)]
pub(crate) struct Damage {
    revision: u64,
    full: u64,
    rows: Vec<u64>,
    pending: bool,
}

impl Damage {
    pub(crate) fn resize(&mut self, rows: u16) {
        self.rows.resize(usize::from(rows) + 1, 0);
        self.invalidate_all();
    }

    pub(crate) fn invalidate_all(&mut self) {
        self.full = self.revision + 1;
        self.pending = true;
    }

    pub(crate) fn track_term(&mut self) {
        self.pending = true;
    }

    pub(crate) fn track_row(&mut self, line: Line) {
        self.rows[(line.0 + 1) as usize] = self.revision + 1;
        self.pending = true;
    }

    pub(crate) fn collect<T>(&mut self, term: &mut Term<T>) {
        if !self.pending {
            return;
        }
        self.revision += 1;
        let offset = term.grid().display_offset();
        match term.damage() {
            TermDamage::Full => self.full = self.revision,
            TermDamage::Partial(rows) if self.full != self.revision => {
                for row in rows {
                    self.rows[row.line - offset + 1] = self.revision;
                }
            }
            TermDamage::Partial(_) => {}
        }
        term.reset_damage();
        self.pending = false;
    }

    fn row_changed(&self, row: Line, since: u64) -> bool {
        self.full > since || (row.0 >= -1 && self.rows[(row.0 + 1) as usize] > since)
    }
}

/// What one subscriber was last sent for one session.
pub(crate) struct Sent {
    revision: u64,
    cols: u16,
    rows: u16,
    display_offset: u32,
    history_size: u32,
    first_row_continues: bool,
    cwd_change_line: u32,
    cwd: Option<PathBuf>,
    cursor: Option<Cursor>,
    mode: TermMode,
    background: u32,
    foreground: u32,
    cursor_color: u32,
    selection: Option<SelectionSpan>,
    has_selection: bool,
    lines: Vec<Row>,
    scratch: RowScratch,
}

/// Frames that bring a subscriber from `sent` to the current screen; empty when nothing changed.
/// More than one frame is returned only when the changed rows need more styles than a frame can index.
pub(crate) fn build<T>(
    term: &Term<T>,
    session: &SessionId,
    sent: &mut Option<Sent>,
    theme: &Theme,
    scrollback_limit: u32,
    (cwd_change_line, cwd): (u32, Option<&PathBuf>),
    damage: &Damage,
) -> Vec<Frame> {
    let grid = term.grid();
    let cols = grid.columns() as u16;
    let rows = grid.screen_lines() as u16;
    let display_offset = grid.display_offset() as u32;
    let history_size = grid.history_size() as u32;
    let previous_line = Line(-(display_offset as i32) - 1);
    let first_row_continues = if previous_line >= grid.topmost_line() {
        grid[previous_line]
            .last()
            .is_some_and(|cell| cell.flags.contains(Flags::WRAPLINE))
    } else {
        history_size == scrollback_limit
    };
    let background = theme.color_at(term.colors(), NamedColor::Background as usize);
    let mut scratch = sent.as_mut().map_or_else(RowScratch::default, |previous| {
        mem::take(&mut previous.scratch)
    });
    let mut previous = sent.take().filter(|previous| {
        (previous.cols, previous.rows, previous.display_offset) == (cols, rows, display_offset)
    });
    let mut lines = previous
        .as_mut()
        .map_or_else(Vec::new, |previous| mem::take(&mut previous.lines));
    lines.resize_with(grid.screen_lines(), Row::default);
    let mut changed = Vec::new();
    let since = previous.as_ref().map(|previous| previous.revision);
    if since != Some(damage.revision) {
        for (row, line) in lines.iter_mut().enumerate() {
            let grid_row = Line(row as i32 - display_offset as i32);
            if since.is_some_and(|revision| !damage.row_changed(grid_row, revision)) {
                continue;
            }
            build_row(
                &grid[grid_row],
                term.colors(),
                theme,
                background,
                &mut scratch,
            );
            if previous.is_none() || *line != scratch.row {
                mem::swap(line, &mut scratch.row);
                changed.push(row);
            }
        }
    }
    let cursor = cursor(term);
    let mode = *term.mode();
    let foreground = theme.color_at(term.colors(), NamedColor::Foreground as usize);
    let cursor_color = theme.color_at(term.colors(), NamedColor::Cursor as usize);
    let range = term
        .selection
        .as_ref()
        .and_then(|selection| selection.to_range(term));
    let has_selection = range.is_some();
    let selection = range.and_then(|range| visible_selection(term, range));

    let unchanged = previous.as_ref().is_some_and(|previous| {
        changed.is_empty()
            && previous.cursor == cursor
            && previous.mode == mode
            && previous.background == background
            && previous.foreground == foreground
            && previous.cursor_color == cursor_color
            && previous.selection == selection
            && previous.has_selection == has_selection
            && previous.history_size == history_size
            && previous.first_row_continues == first_row_continues
            && previous.cwd_change_line == cwd_change_line
            && previous.cwd.as_ref() == cwd
    });

    let mut frames = Vec::new();
    if !unchanged {
        let full = previous.is_none();
        let wire_mode = wire_mode(mode);
        let frame =
            |full: bool, more_parts: bool, styles: Vec<Style>, lines: Vec<FrameLine>| Frame {
                session: session.clone(),
                cols,
                rows,
                display_offset,
                history_size,
                first_row_continues,
                cwd_change_line,
                cwd: cwd.cloned(),
                cursor,
                mode: wire_mode,
                background,
                foreground,
                cursor_color,
                selection,
                has_selection,
                full,
                more_parts,
                styles,
                lines,
            };
        let mut styles = Vec::new();
        let mut style_index: HashMap<Style, u16> = HashMap::new();
        let mut frame_lines = Vec::new();
        let mut remap = Vec::new();
        for row in changed {
            let line = &lines[row];
            if styles.len() + line.styles.len() > MAX_STYLES
                && styles.len()
                    + line
                        .styles
                        .iter()
                        .filter(|style| !style_index.contains_key(style))
                        .count()
                    > MAX_STYLES
            {
                frames.push(frame(
                    full && frames.is_empty(),
                    true,
                    mem::take(&mut styles),
                    mem::take(&mut frame_lines),
                ));
                style_index.clear();
            }
            remap.clear();
            remap.extend(line.styles.iter().map(|style| {
                *style_index.entry(*style).or_insert_with(|| {
                    styles.push(*style);
                    (styles.len() - 1) as u16
                })
            }));
            frame_lines.push(FrameLine {
                row: row as u16,
                wrap: line.wrap,
                cells: line
                    .cells
                    .iter()
                    .map(|cell| Cell {
                        ch: cell.ch,
                        style: remap[usize::from(cell.style)],
                    })
                    .collect(),
                zerowidth: line.zerowidth.clone(),
                links: line.links.clone(),
            });
        }
        frames.push(frame(full && frames.is_empty(), false, styles, frame_lines));
    }
    *sent = Some(Sent {
        revision: damage.revision,
        cols,
        rows,
        display_offset,
        history_size,
        first_row_continues,
        cwd_change_line,
        cwd: cwd.cloned(),
        cursor,
        mode,
        background,
        foreground,
        cursor_color,
        selection,
        has_selection,
        lines,
        scratch,
    });
    frames
}

pub(crate) fn wire_mode(mode: TermMode) -> TerminalMode {
    [
        (TermMode::ALT_SCREEN, TerminalMode::ALT_SCREEN),
        (TermMode::ALTERNATE_SCROLL, TerminalMode::ALTERNATE_SCROLL),
        (TermMode::APP_CURSOR, TerminalMode::APP_CURSOR),
        (TermMode::BRACKETED_PASTE, TerminalMode::BRACKETED_PASTE),
        (
            TermMode::MOUSE_REPORT_CLICK,
            TerminalMode::MOUSE_REPORT_CLICK,
        ),
        (TermMode::MOUSE_DRAG, TerminalMode::MOUSE_DRAG),
        (TermMode::MOUSE_MOTION, TerminalMode::MOUSE_MOTION),
        (TermMode::SGR_MOUSE, TerminalMode::SGR_MOUSE),
        (TermMode::UTF8_MOUSE, TerminalMode::UTF8_MOUSE),
        (
            TermMode::DISAMBIGUATE_ESC_CODES,
            TerminalMode::DISAMBIGUATE_ESC_CODES,
        ),
        (
            TermMode::REPORT_EVENT_TYPES,
            TerminalMode::REPORT_EVENT_TYPES,
        ),
        (
            TermMode::REPORT_ALTERNATE_KEYS,
            TerminalMode::REPORT_ALTERNATE_KEYS,
        ),
        (
            TermMode::REPORT_ALL_KEYS_AS_ESC,
            TerminalMode::REPORT_ALL_KEYS_AS_ESC,
        ),
        (
            TermMode::REPORT_ASSOCIATED_TEXT,
            TerminalMode::REPORT_ASSOCIATED_TEXT,
        ),
    ]
    .into_iter()
    .filter(|(engine, _)| mode.contains(*engine))
    .fold(TerminalMode::empty(), |flags, (_, wire)| flags | wire)
}

fn build_row(
    row: &GridRow<TermCell>,
    colors: &Colors,
    theme: &Theme,
    default_background: u32,
    scratch: &mut RowScratch,
) {
    let RowScratch {
        row: line,
        styles: row_styles,
        adjusted_text_colors,
    } = scratch;
    row_styles.clear();
    let cells = &row[..];
    line.wrap = match cells.last().map(|cell| cell.flags) {
        Some(flags) if flags.contains(Flags::WRAPLINE | Flags::LEADING_WIDE_CHAR_SPACER) => {
            LineWrap::BeforeWideChar
        }
        Some(flags) if flags.contains(Flags::WRAPLINE) => LineWrap::AtLastCell,
        _ => LineWrap::None,
    };
    line.cells.clear();
    line.cells.reserve(cells.len());
    line.styles.clear();
    line.zerowidth.clear();
    line.links.clear();
    let mut previous_style = None;
    let mut penultimate_style = None;
    let mut previous_link = None;
    for (column, cell) in cells.iter().enumerate() {
        let column = column as u16;
        let (ch, width) = if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            (' ', style_flags::WIDE_SPACER)
        } else if cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
            (' ', 0)
        } else if cell.flags.contains(Flags::WIDE_CHAR) {
            (cell.c, style_flags::WIDE)
        } else if cell.c == '\t' {
            (' ', 0)
        } else {
            (cell.c, 0)
        };
        let underline_color = cell.underline_color();
        let style_key = (cell.fg, cell.bg, cell.flags, underline_color);
        let index = match (previous_style, penultimate_style) {
            (Some((previous, index)), _) if previous == style_key => index,
            (_, Some((previous, index))) if previous == style_key => {
                mem::swap(&mut previous_style, &mut penultimate_style);
                index
            }
            _ => {
                let style = style(
                    cell,
                    colors,
                    width,
                    theme,
                    default_background,
                    adjusted_text_colors,
                    underline_color,
                );
                let index = *row_styles.entry(style).or_insert_with(|| {
                    line.styles.push(style);
                    (line.styles.len() - 1) as u16
                });
                penultimate_style = previous_style.replace((style_key, index));
                index
            }
        };
        line.cells.push(Cell { ch, style: index });
        if let Some(chars) = cell.zerowidth()
            && !chars.is_empty()
        {
            line.zerowidth.push((column, chars.iter().collect()));
        }
        let link = cell
            .hyperlink()
            .filter(|link| link.uri().len() <= MAX_LINK_BYTES);
        if let Some(current) = &link {
            match line.links.last_mut() {
                Some(last) if previous_link.as_ref() == Some(current) => last.end_col = column + 1,
                _ => line.links.push(Hyperlink {
                    start_col: column,
                    end_col: column + 1,
                    uri: current.uri().to_owned(),
                }),
            }
        }
        previous_link = link;
    }
}

fn style(
    cell: &TermCell,
    colors: &Colors,
    width: u16,
    theme: &Theme,
    default_background: u32,
    adjusted_text_colors: &mut HashMap<(u32, u32), u32>,
    underline_color: Option<Color>,
) -> Style {
    let (text_color, bg) = if cell.flags.contains(Flags::INVERSE) {
        (cell.bg, Some(theme.resolve(cell.fg, colors)))
    } else {
        let text_color = if cell.flags.contains(Flags::BOLD)
            && !cell.flags.contains(Flags::DIM)
            && cell.fg == Color::Named(NamedColor::Foreground)
        {
            Color::Named(NamedColor::BrightForeground)
        } else {
            cell.fg
        };
        let bg = (cell.bg != Color::Named(NamedColor::Background))
            .then(|| theme.resolve(cell.bg, colors));
        (text_color, bg)
    };
    let mut fg = theme.resolve(text_color, colors);
    if let Some(background) = bg
        && is_theme_text_color(text_color, colors)
    {
        let full = adjusted_text_colors.len() == MAX_ADJUSTED_TEXT_COLORS;
        fg = match adjusted_text_colors.entry((fg, background)) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                let adjusted = ensure_text_contrast(fg, background);
                if full {
                    let key = entry.into_key();
                    adjusted_text_colors.clear();
                    adjusted_text_colors.insert(key, adjusted);
                } else {
                    entry.insert(adjusted);
                }
                adjusted
            }
        };
    }
    if cell.flags.contains(Flags::DIM) {
        fg = dim_color(fg, bg.unwrap_or(default_background));
    }
    let flags = STYLE_FLAGS
        .iter()
        .filter(|(flag, _)| cell.flags.contains(*flag))
        .fold(width, |flags, (_, style_flag)| flags | style_flag);
    Style {
        fg,
        bg,
        flags,
        underline_color: underline_color.map(|color| theme.resolve(color, colors)),
    }
}

fn visible_selection<T>(term: &Term<T>, range: SelectionRange) -> Option<SelectionSpan> {
    let grid = term.grid();
    let offset = grid.display_offset() as i32;
    let rows = grid.screen_lines() as i32;
    let (first, last) = (range.start.line.0 + offset, range.end.line.0 + offset);
    if last < 0 || first >= rows {
        return None;
    }
    let start = if first < 0 {
        (0, 0)
    } else {
        let row = &grid[range.start.line];
        let mut col = range.start.column;
        if col.0 > 0
            && row[col].flags.contains(Flags::WIDE_CHAR_SPACER)
            && row[col - 1].flags.contains(Flags::WIDE_CHAR)
        {
            col -= 1;
        }
        (first as u16, col.0 as u16)
    };
    let end = if last >= rows {
        ((rows - 1) as u16, (grid.columns() - 1) as u16)
    } else {
        let row = &grid[range.end.line];
        let mut col = range.end.column;
        if col < grid.last_column()
            && row[col].flags.contains(Flags::WIDE_CHAR)
            && row[col + 1].flags.contains(Flags::WIDE_CHAR_SPACER)
        {
            col += 1;
        }
        (last as u16, col.0 as u16)
    };
    Some(SelectionSpan { start, end })
}

fn cursor<T>(term: &Term<T>) -> Option<Cursor> {
    let grid = term.grid();
    let point = grid.cursor.point;
    let row = point.line.0 + grid.display_offset() as i32;
    if row >= grid.screen_lines() as i32 {
        return None;
    }
    let visible_shape = match term.cursor_style().shape {
        _ if !term.mode().contains(TermMode::SHOW_CURSOR) => None,
        TermCursorShape::Block | TermCursorShape::HollowBlock => Some(CursorShape::Block),
        TermCursorShape::Underline => Some(CursorShape::Underline),
        TermCursorShape::Beam => Some(CursorShape::Beam),
        TermCursorShape::Hidden => None,
    };
    let mut col = point.column.0;
    if grid[point].flags.contains(Flags::WIDE_CHAR_SPACER) {
        col = col.saturating_sub(1);
    }
    Some(Cursor {
        row: row as u16,
        col: col as u16,
        visible_shape,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::to_rgb;
    use fief_core::theme::Appearance;

    #[test]
    fn every_wire_mode_flag_maps_from_exactly_one_engine_flag() {
        assert_eq!(wire_mode(TermMode::default()), TerminalMode::default());
        let flags = [
            (TermMode::ALT_SCREEN, TerminalMode::ALT_SCREEN),
            (TermMode::ALTERNATE_SCROLL, TerminalMode::ALTERNATE_SCROLL),
            (TermMode::APP_CURSOR, TerminalMode::APP_CURSOR),
            (TermMode::BRACKETED_PASTE, TerminalMode::BRACKETED_PASTE),
            (
                TermMode::MOUSE_REPORT_CLICK,
                TerminalMode::MOUSE_REPORT_CLICK,
            ),
            (TermMode::MOUSE_DRAG, TerminalMode::MOUSE_DRAG),
            (TermMode::MOUSE_MOTION, TerminalMode::MOUSE_MOTION),
            (TermMode::SGR_MOUSE, TerminalMode::SGR_MOUSE),
            (TermMode::UTF8_MOUSE, TerminalMode::UTF8_MOUSE),
            (
                TermMode::DISAMBIGUATE_ESC_CODES,
                TerminalMode::DISAMBIGUATE_ESC_CODES,
            ),
            (
                TermMode::REPORT_EVENT_TYPES,
                TerminalMode::REPORT_EVENT_TYPES,
            ),
            (
                TermMode::REPORT_ALTERNATE_KEYS,
                TerminalMode::REPORT_ALTERNATE_KEYS,
            ),
            (
                TermMode::REPORT_ALL_KEYS_AS_ESC,
                TerminalMode::REPORT_ALL_KEYS_AS_ESC,
            ),
            (
                TermMode::REPORT_ASSOCIATED_TEXT,
                TerminalMode::REPORT_ASSOCIATED_TEXT,
            ),
        ];
        for bit in 0..u32::BITS {
            let engine = TermMode::from_bits_retain(1 << bit);
            let expected = flags
                .iter()
                .find(|(flag, _)| *flag == engine)
                .map_or(TerminalMode::empty(), |(_, wire)| *wire);
            let actual = wire_mode(engine);
            assert_eq!(actual, expected, "{engine:?}");
            for (flag, wire) in flags {
                assert_eq!(actual.contains(wire), engine == flag);
            }
        }
        assert_eq!(
            wire_mode(TermMode::KITTY_KEYBOARD_PROTOCOL),
            TerminalMode::KITTY_KEYBOARD_PROTOCOL,
        );
        assert_eq!(
            wire_mode(TermMode::all()),
            flags
                .into_iter()
                .fold(TerminalMode::empty(), |all, (_, wire)| all | wire),
        );
    }

    fn build_with_theme<T>(
        term: &Term<T>,
        id: &SessionId,
        sent: &mut Option<Sent>,
        theme: &Theme,
    ) -> Vec<Frame> {
        let mut damage = Damage::default();
        damage.revision = sent.as_ref().map_or(0, |previous| previous.revision + 1);
        damage.full = damage.revision;
        super::build(term, id, sent, theme, 10_000, (0, None), &damage)
    }

    fn build<T>(term: &Term<T>, id: &SessionId, sent: &mut Option<Sent>) -> Vec<Frame> {
        build_with_theme(term, id, sent, Appearance::Dark.theme())
    }
    use alacritty_terminal::{
        event::VoidListener,
        grid::Scroll,
        index::{Column, Point, Side},
        selection::{Selection, SelectionType},
        term::{Config, test::TermSize},
        vte::ansi::Processor,
    };

    fn terminal(cols: usize, rows: usize) -> Term<VoidListener> {
        Term::new(Config::default(), &TermSize::new(cols, rows), VoidListener)
    }

    fn feed(term: &mut Term<VoidListener>, bytes: &[u8]) {
        let mut parser: Processor = Processor::new();
        parser.advance(term, bytes);
    }

    fn id() -> SessionId {
        SessionId("s".into())
    }

    fn text(line: &FrameLine) -> String {
        line.cells
            .iter()
            .map(|cell| cell.ch)
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    fn style_of(frame: &Frame, line: usize, col: usize) -> &Style {
        &frame.styles[usize::from(frame.lines[line].cells[col].style)]
    }

    #[test]
    fn theme_white_text_reaches_minimum_contrast_on_ansi_backgrounds() {
        for (appearance, sequence, foreground, background) in [
            (Appearance::Light, "\x1b[97;44mX", 15, 4),
            (Appearance::Light, "\x1b[37;44mX", 7, 4),
            (Appearance::Light, "\x1b[38;5;7;44mX", 7, 4),
            (Appearance::Dark, "\x1b[37;41mX", 7, 1),
        ] {
            let theme = appearance.theme();
            let mut term = terminal(10, 3);
            feed(&mut term, sequence.as_bytes());
            let frames = build_with_theme(&term, &id(), &mut None, theme);
            let style = style_of(&frames[0], 0, 0);
            let background = theme.indexed(background);
            assert_eq!(style.bg, Some(background));
            let foreground = to_rgb(theme.indexed(foreground));
            let adjusted = to_rgb(style.fg);
            assert!(
                adjusted.contrast(to_rgb(background)) >= 4.5,
                "{appearance:?} {sequence:?}"
            );
            if appearance == Appearance::Light {
                assert!(adjusted.luminance() > foreground.luminance());
            }
        }
    }

    #[test]
    fn default_text_reaches_minimum_contrast_on_an_rgb_background() {
        let theme = Appearance::Light.theme();
        let mut term = terminal(10, 3);
        feed(&mut term, b"\x1b[48;2;20;20;20mX");
        let frames = build_with_theme(&term, &id(), &mut None, theme);
        let style = style_of(&frames[0], 0, 0);
        assert_eq!(style.bg, Some(0x141414));
        let original = to_rgb(theme.terminal_foreground);
        let adjusted = to_rgb(style.fg);
        assert!(adjusted.contrast(to_rgb(0x141414)) >= 4.5);
        let red_to_green = i32::from(adjusted.g) - i32::from(adjusted.r);
        let red_to_blue = i32::from(adjusted.b) - i32::from(adjusted.r);
        assert!(red_to_green > 0 && red_to_blue > red_to_green);
        let original_red_to_green = i32::from(original.g) - i32::from(original.r);
        let original_red_to_blue = i32::from(original.b) - i32::from(original.r);
        assert!(
            (red_to_green * original_red_to_blue - red_to_blue * original_red_to_green).abs()
                <= original_red_to_blue
        );
    }

    #[test]
    fn contrast_cache_reuses_rgb_pairs_across_frames_and_theme_changes() {
        let mut term = terminal(10, 1);
        let mut sent = None;
        for (appearance, output) in [
            (Appearance::Light, "\x1b[48;2;20;20;20mX"),
            (Appearance::Light, "\rY"),
            (Appearance::Dark, "\rZ"),
            (Appearance::Light, "\rQ"),
        ] {
            feed(&mut term, output.as_bytes());
            let frames = build_with_theme(&term, &id(), &mut sent, appearance.theme());
            let fresh = build_with_theme(&term, &id(), &mut None, appearance.theme());
            assert_eq!(frames[0].lines, fresh[0].lines);
            assert_eq!(frames[0].styles, fresh[0].styles);
        }
        assert_eq!(sent.unwrap().scratch.adjusted_text_colors.len(), 2);
    }

    #[test]
    fn changing_rgb_backgrounds_cannot_grow_the_contrast_cache_without_bound() {
        let mut term = terminal(1, 1);
        let mut sent = None;
        let theme = Appearance::Light.theme();
        for color in 0..MAX_ADJUSTED_TEXT_COLORS + 20 {
            let sequence = format!(
                "\r\x1b[48;2;{};{};{}mX",
                color >> 16,
                color >> 8 & 255,
                color & 255
            );
            feed(&mut term, sequence.as_bytes());
            let frame = build_with_theme(&term, &id(), &mut sent, theme).remove(0);
            assert_eq!(
                style_of(&frame, 0, 0).fg,
                ensure_text_contrast(theme.terminal_foreground, color as u32)
            );
            assert!(
                sent.as_ref().unwrap().scratch.adjusted_text_colors.len()
                    <= MAX_ADJUSTED_TEXT_COLORS
            );
        }
    }

    #[test]
    fn program_text_colors_and_sufficient_theme_colors_keep_their_values() {
        let theme = Appearance::Light.theme();
        for (sequence, expected) in [
            ("\x1b[38;2;9;105;219;44mX", 0x0969db),
            ("\x1b[38;5;243;44mX", theme.indexed(243)),
            ("\x1b]4;7;rgb:09/69/db\x1b\\\x1b[37;44mX", 0x0969db),
            ("\x1b]10;rgb:09/69/db\x1b\\\x1b[44mX", 0x0969db),
            ("\x1b]10;rgb:09/69/db\x1b\\\x1b[1;44mX", 0x0969db),
            ("\x1b[37mX", theme.indexed(7)),
            ("\x1b[30;48;2;255;255;255mX", theme.indexed(0)),
        ] {
            let mut term = terminal(10, 3);
            feed(&mut term, sequence.as_bytes());
            let frames = build_with_theme(&term, &id(), &mut None, theme);
            assert_eq!(style_of(&frames[0], 0, 0).fg, expected, "{sequence:?}");
        }

        let mut term = terminal(10, 3);
        feed(&mut term, b"\x1b[30mX");
        let frames = build(&term, &id(), &mut None);
        assert_eq!(
            style_of(&frames[0], 0, 0).fg,
            Appearance::Dark.theme().indexed(0)
        );
    }

    #[test]
    fn inverse_contrast_uses_the_swapped_text_source_and_background() {
        for appearance in [Appearance::Light, Appearance::Dark] {
            let theme = appearance.theme();
            let mut term = terminal(10, 3);
            feed(&mut term, b"\x1b[7;33mX");
            let frames = build_with_theme(&term, &id(), &mut None, theme);
            let style = style_of(&frames[0], 0, 0);
            assert_eq!(style.bg, Some(theme.indexed(3)));
            assert!(
                to_rgb(style.fg).contrast(to_rgb(theme.indexed(3))) >= 4.5,
                "{appearance:?}"
            );
        }

        let theme = Appearance::Light.theme();
        let mut term = terminal(10, 3);
        feed(
            &mut term,
            b"\x1b[7;34;48;5;7mA\x1b[7;34;48;2;9;105;219mB\x1b]11;rgb:09/69/db\x1b\\\x1b[7;34;49mC",
        );
        let frames = build_with_theme(&term, &id(), &mut None, theme);
        let adjusted = style_of(&frames[0], 0, 0);
        assert_eq!(adjusted.bg, Some(theme.indexed(4)));
        assert!(to_rgb(adjusted.fg).contrast(to_rgb(theme.indexed(4))) >= 4.5);
        assert_eq!(style_of(&frames[0], 0, 1).fg, 0x0969db);
        assert_eq!(style_of(&frames[0], 0, 2).fg, 0x0969db);
    }

    #[test]
    fn contrast_adjusts_bright_text_and_precedes_dim_blending() {
        let theme = Appearance::Light.theme();
        let mut term = terminal(10, 3);
        feed(&mut term, b"\x1b[1;48;2;64;64;64mB\x1b[0;97;44mN\x1b[2mD");
        let frames = build_with_theme(&term, &id(), &mut None, theme);
        let bright = to_rgb(style_of(&frames[0], 0, 0).fg);
        assert_eq!((bright.r, bright.g), (bright.g, bright.b));
        assert!(bright.contrast(to_rgb(0x404040)) >= 4.5);
        let normal = style_of(&frames[0], 0, 1);
        let dim = style_of(&frames[0], 0, 2);
        assert_ne!(normal.fg, theme.indexed(15));
        assert_eq!(dim.fg, dim_color(normal.fg, theme.indexed(4)));
    }

    #[test]
    fn dim_inverse_text_blends_toward_the_swapped_background() {
        for appearance in [Appearance::Light, Appearance::Dark] {
            let mut term = terminal(10, 3);
            feed(&mut term, b"\x1b[7mI\x1b[2mD");
            let frames = build_with_theme(&term, &id(), &mut None, appearance.theme());
            let normal = style_of(&frames[0], 0, 0);
            let dim = style_of(&frames[0], 0, 1);
            let background = normal.bg.unwrap();

            assert_eq!(dim.bg, Some(background));
            assert_ne!(dim.fg, normal.fg, "{appearance:?}");
            for shift in [16, 8, 0] {
                let channel = |color: u32| (color >> shift) & 0xff;
                assert_eq!(
                    channel(dim.fg),
                    (2 * channel(normal.fg) + channel(background)) / 3,
                    "{appearance:?} channel {shift}"
                );
            }
        }
    }

    #[test]
    fn dim_text_repaints_when_osc_11_changes_the_default_background() {
        let mut term = terminal(10, 3);
        let mut sent = None;
        feed(&mut term, b"\x1b[2;38;2;144;192;240mD");
        let initial = build(&term, &id(), &mut sent);

        feed(&mut term, b"\x1b]11;rgb:10/20/30\x1b\\");
        let frames = build(&term, &id(), &mut sent);
        let frame = &frames[0];
        assert_eq!(frame.background, 0x102030);
        assert_eq!(frame.lines.len(), 1);
        assert_eq!(frame.lines[0].row, 0);
        let dim = style_of(frame, 0, 0);
        assert_eq!(dim.bg, None);
        assert_ne!(dim.fg, style_of(&initial[0], 0, 0).fg);
        assert_eq!(dim.fg, 0x658ab0);
    }

    #[test]
    fn dim_text_blends_toward_its_own_background() {
        let mut term = terminal(10, 3);
        feed(&mut term, b"\x1b[2;38;2;144;192;240;48;2;16;32;48mD");
        let frames = build(&term, &id(), &mut None);
        let dim = style_of(&frames[0], 0, 0);
        assert_eq!((dim.fg, dim.bg), (0x658ab0, Some(0x102030)));
    }

    #[test]
    fn a_changed_default_background_is_sent_without_row_changes() {
        let mut term = terminal(10, 3);
        let mut sent = None;
        let first = build(&term, &id(), &mut sent);
        assert_eq!(
            first[0].background,
            Appearance::Dark.theme().terminal_background
        );

        feed(&mut term, b"\x1b]11;rgb:10/20/30\x1b\\");
        let changed = build(&term, &id(), &mut sent);
        assert_eq!(changed.len(), 1);
        assert_eq!(
            (changed[0].background, changed[0].lines.len()),
            (0x102030, 0)
        );

        feed(&mut term, b"\x1b]111\x1b\\");
        let reset = build(&term, &id(), &mut sent);
        assert_eq!(
            reset[0].background,
            Appearance::Dark.theme().terminal_background
        );
    }

    #[test]
    fn first_frame_is_full_and_later_frames_carry_changed_rows() {
        let mut term = terminal(10, 3);
        let mut sent = None;
        feed(&mut term, b"ab\r\ncd");

        let frames = build(&term, &id(), &mut sent);
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        assert!(frame.full);
        assert_eq!((frame.cols, frame.rows, frame.lines.len()), (10, 3, 3));
        assert_eq!(
            frame.lines.iter().map(text).collect::<Vec<_>>(),
            ["ab", "cd", ""]
        );
        assert_eq!(
            frame.cursor,
            Some(Cursor {
                row: 1,
                col: 2,
                visible_shape: Some(CursorShape::Block)
            })
        );
        assert_eq!(frame.styles.len(), 1);

        assert!(build(&term, &id(), &mut sent).is_empty());

        feed(&mut term, b"e");
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(frames.len(), 1);
        assert!(!frames[0].full);
        assert_eq!(
            frames[0]
                .lines
                .iter()
                .map(|line| (line.row, text(line)))
                .collect::<Vec<_>>(),
            [(1, "cde".into())]
        );
        assert_eq!(frames[0].cursor.map(|cursor| cursor.col), Some(3));
    }

    #[test]
    fn wrapping_updates_the_previous_row_even_when_its_text_is_unchanged() {
        let mut term = terminal(4, 3);
        let mut sent = None;
        feed(&mut term, b"abcd");
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(frames[0].lines[0].wrap, LineWrap::None);

        feed(&mut term, b"e\r\nf");
        let frames = build(&term, &id(), &mut sent);
        assert!(!frames[0].full);
        assert_eq!(
            frames[0]
                .lines
                .iter()
                .map(|line| (line.row, text(line), line.wrap))
                .collect::<Vec<_>>(),
            [
                (0, "abcd".into(), LineWrap::AtLastCell),
                (1, "e".into(), LineWrap::None),
                (2, "f".into(), LineWrap::None)
            ]
        );
    }

    #[test]
    fn frames_report_wraps_from_the_row_just_above_the_viewport() {
        let mut term = terminal(4, 2);
        let mut sent = None;
        feed(&mut term, b"abcdefghij");
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(text(&frames[0].lines[0]), "efgh");
        assert!(frames[0].first_row_continues);

        term.scroll_display(Scroll::Top);
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(text(&frames[0].lines[0]), "abcd");
        assert!(!frames[0].first_row_continues);

        term.scroll_display(Scroll::Bottom);
        feed(&mut term, b"\r\nk\r\nl");
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(text(&frames[0].lines[0]).trim_end(), "k");
        assert!(!frames[0].first_row_continues);
    }

    #[test]
    fn cursor_or_mode_changes_send_frames_without_lines() {
        let mut term = terminal(10, 3);
        let mut sent = None;
        build(&term, &id(), &mut sent);

        feed(&mut term, b"\x1b[?25l");
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(
            (frames.len(), frames[0].full, frames[0].lines.len()),
            (1, false, 0)
        );
        assert_eq!(
            frames[0].cursor,
            Some(Cursor {
                row: 0,
                col: 0,
                visible_shape: None
            })
        );

        feed(&mut term, b"\x1b[?1h");
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(frames[0].lines.len(), 0);
        assert!(frames[0].mode.contains(TerminalMode::APP_CURSOR));

        feed(&mut term, b"\x1b[?25h\x1b[6 q");
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(
            frames[0].cursor.and_then(|cursor| cursor.visible_shape),
            Some(CursorShape::Beam)
        );
    }

    #[test]
    fn scrolling_and_resizing_send_full_frames() {
        let mut term = terminal(10, 2);
        let mut sent = None;
        feed(&mut term, b"1\r\n2\r\n3\r\n4");
        build(&term, &id(), &mut sent);

        term.scroll_display(Scroll::Delta(1));
        let frames = build(&term, &id(), &mut sent);
        let frame = &frames[0];
        assert!(frame.full);
        assert_eq!(
            (frame.display_offset, frame.history_size, frame.cursor),
            (1, 2, None)
        );
        assert_eq!(frame.lines.iter().map(text).collect::<Vec<_>>(), ["2", "3"]);

        term.scroll_display(Scroll::Bottom);
        term.resize(TermSize::new(12, 2));
        let frames = build(&term, &id(), &mut sent);
        assert!(frames[0].full);
        assert_eq!((frames[0].cols, frames[0].lines.len()), (12, 2));
    }

    #[test]
    fn selection_span_follows_the_view_and_is_clipped_to_it() {
        let mut term = terminal(4, 2);
        let mut sent = None;
        feed(&mut term, b"a\r\nb\r\nc\r\nd");
        term.selection = Some(Selection::new(
            SelectionType::Lines,
            Point::new(Line(0), Column(0)),
            Side::Left,
        ));
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(
            frames[0].selection,
            Some(SelectionSpan {
                start: (0, 0),
                end: (0, 3)
            })
        );

        term.scroll_display(Scroll::Delta(1));
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(
            frames[0].selection,
            Some(SelectionSpan {
                start: (1, 0),
                end: (1, 3)
            })
        );

        let mut across = Selection::new(
            SelectionType::Simple,
            Point::new(Line(-2), Column(1)),
            Side::Left,
        );
        across.update(Point::new(Line(1), Column(2)), Side::Right);
        term.selection = Some(across);
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(
            frames[0].selection,
            Some(SelectionSpan {
                start: (0, 0),
                end: (1, 3)
            })
        );

        term.selection = None;
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].selection, None);
        assert!(!frames[0].has_selection);

        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point::new(Line(-2), Column(0)),
            Side::Left,
        ));
        assert!(build(&term, &id(), &mut sent).is_empty());

        term.selection
            .as_mut()
            .unwrap()
            .update(Point::new(Line(-2), Column(1)), Side::Right);
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].selection, None);
        assert!(frames[0].has_selection);
        assert!(frames[0].lines.is_empty());
        term.selection
            .as_mut()
            .unwrap()
            .update(Point::new(Line(-2), Column(2)), Side::Right);
        assert!(build(&term, &id(), &mut sent).is_empty());

        term.selection = None;
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].selection, None);
        assert!(!frames[0].has_selection);
        assert!(frames[0].lines.is_empty());
    }

    #[test]
    fn selection_span_includes_the_wide_character_before_its_selected_spacer() {
        let mut term = terminal(4, 2);
        feed(&mut term, "한ab".as_bytes());
        let spacer = Point::new(Line(0), Column(1));
        let mut selection = Selection::new(SelectionType::Simple, spacer, Side::Left);
        selection.update(spacer, Side::Right);
        term.selection = Some(selection);

        let frames = build(&term, &id(), &mut None);
        assert_eq!(
            frames[0].selection,
            Some(SelectionSpan {
                start: (0, 0),
                end: (0, 1),
            })
        );
    }

    #[test]
    fn selection_span_includes_the_spacer_after_its_selected_wide_character() {
        let mut term = terminal(4, 2);
        feed(&mut term, "ab한".as_bytes());
        let wide = Point::new(Line(0), Column(2));
        let mut selection = Selection::new(SelectionType::Simple, wide, Side::Left);
        selection.update(wide, Side::Right);
        term.selection = Some(selection);

        let frames = build(&term, &id(), &mut None);
        assert_eq!(
            frames[0].selection,
            Some(SelectionSpan {
                start: (0, 2),
                end: (0, 3),
            })
        );
    }

    #[test]
    fn selection_span_stops_at_a_wide_character_whose_spacer_was_deleted() {
        let mut term = terminal(4, 2);
        feed(&mut term, "한X\x1b[2G\x1b[P".as_bytes());
        let wide = Point::new(Line(0), Column(0));
        let mut selection = Selection::new(SelectionType::Simple, wide, Side::Left);
        selection.update(wide, Side::Right);
        term.selection = Some(selection);

        let frames = build(&term, &id(), &mut None);
        assert_eq!(
            frames[0].selection,
            Some(SelectionSpan {
                start: (0, 0),
                end: (0, 0),
            })
        );
    }

    #[test]
    fn wide_characters_use_wide_and_spacer_cells() {
        let mut term = terminal(3, 2);
        let mut sent = None;
        feed(&mut term, "한a".as_bytes());
        let frames = build(&term, &id(), &mut sent);
        let frame = &frames[0];

        let first = &frame.lines[0];
        assert_eq!(
            first.cells.iter().map(|cell| cell.ch).collect::<String>(),
            "한 a"
        );
        assert_eq!(style_of(frame, 0, 0).flags, style_flags::WIDE);
        assert_eq!(style_of(frame, 0, 1).flags, style_flags::WIDE_SPACER);
        assert_eq!(style_of(frame, 0, 2).flags, 0);
    }

    #[test]
    fn leading_wide_spacer_is_blank() {
        let mut term = terminal(3, 3);
        let mut sent = None;
        feed(&mut term, "ab글".as_bytes());
        let frames = build(&term, &id(), &mut sent);
        let frame = &frames[0];
        assert_eq!(frame.lines[0].wrap, LineWrap::BeforeWideChar);
        assert_eq!(
            frame.lines[0]
                .cells
                .iter()
                .map(|cell| cell.ch)
                .collect::<String>(),
            "ab "
        );
        assert_eq!(style_of(frame, 0, 2).flags, 0);
        assert_eq!(frame.lines[1].cells[0].ch, '글');
        assert_eq!(style_of(frame, 1, 0).flags, style_flags::WIDE);
        assert_eq!(style_of(frame, 1, 1).flags, style_flags::WIDE_SPACER);
    }

    #[test]
    fn styles_resolve_colors_inverse_flags_and_are_deduplicated() {
        let mut term = terminal(8, 1);
        let mut sent = None;
        feed(
            &mut term,
            b"\x1b[1;3;31mR\x1b[0m\x1b[7mI\x1b[0m\x1b[42mG\x1b[0m\x1b[4:3;58;2;1;2;3mU\x1b[0m\x1b[9;2;8mS\x1b[0m\tx",
        );
        let frames = build(&term, &id(), &mut sent);
        let frame = &frames[0];
        let red = style_of(frame, 0, 0);
        assert_eq!(
            *red,
            Style {
                fg: Appearance::Dark.theme().indexed(1),
                bg: None,
                flags: style_flags::BOLD | style_flags::ITALIC,
                underline_color: None
            }
        );
        assert_eq!(
            style_of(frame, 0, 1),
            &Style {
                fg: Appearance::Dark.theme().terminal_background,
                bg: Some(Appearance::Dark.theme().terminal_foreground),
                flags: 0,
                underline_color: None
            }
        );
        assert_eq!(
            style_of(frame, 0, 2).bg,
            Some(Appearance::Dark.theme().indexed(2))
        );
        assert_eq!(style_of(frame, 0, 3).flags, style_flags::UNDERCURL);
        assert_eq!(style_of(frame, 0, 3).underline_color, Some(0x010203));
        assert_eq!(
            style_of(frame, 0, 4).flags,
            style_flags::STRIKEOUT | style_flags::DIM | style_flags::HIDDEN
        );
        assert_eq!(text(&frame.lines[0]), "RIGUS  x");
        assert_eq!(frame.styles.len(), 6);
    }

    #[test]
    fn a_palette_change_updates_existing_runs_with_distinct_underline_colors() {
        let mut term = terminal(12, 2);
        let mut sent = None;
        feed(
            &mut term,
            b"\x1b[31;4;58;2;1;2;3mAA\x1b[58;2;4;5;6mBB\x1b[0m",
        );
        build(&term, &id(), &mut sent);
        feed(&mut term, b"\x1b]4;1;rgb:11/22/33\x1b\\");
        let frames = build(&term, &id(), &mut sent);
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        assert!(!frame.full);
        assert_eq!(frame.lines.len(), 1);
        for (column, underline_color) in [0x010203, 0x010203, 0x040506, 0x040506]
            .into_iter()
            .enumerate()
        {
            let style = style_of(frame, 0, column);
            assert_eq!(style.fg, 0x112233);
            assert_eq!(style.underline_color, Some(underline_color));
        }
        assert!(build(&term, &id(), &mut sent).is_empty());
    }

    #[test]
    fn dim_and_bright_foregrounds_follow_the_active_appearance() {
        let mut term = terminal(8, 2);
        feed(&mut term, b"\x1b[2;38;2;18;52;86mD\x1b[0;1mB\x1b[0m");
        let mut sent = None;
        for (appearance, dim, bright) in [
            (Appearance::Dark, 0x152d45, 0xffffff),
            (Appearance::Light, 0x61778e, 0x000000),
        ] {
            let frames = build_with_theme(&term, &id(), &mut sent, appearance.theme());
            assert_eq!(style_of(&frames[0], 0, 0).fg, dim);
            assert_eq!(style_of(&frames[0], 0, 1).fg, bright);
        }
    }

    #[test]
    fn hyperlinks_and_zero_width_characters_are_per_column() {
        let mut term = terminal(12, 1);
        let mut sent = None;
        feed(
            &mut term,
            "\x1b]8;;http://a\x1b\\link\x1b]8;;\x1b\\ e\u{301}\x1b]8;id=x;http://b\x1b\\b\x1b]8;id=y;http://b\x1b\\c\x1b]8;;\x1b\\"
                .as_bytes(),
        );
        let frames = build(&term, &id(), &mut sent);
        let line = &frames[0].lines[0];
        assert_eq!(
            line.links,
            [
                Hyperlink {
                    start_col: 0,
                    end_col: 4,
                    uri: "http://a".into()
                },
                Hyperlink {
                    start_col: 6,
                    end_col: 7,
                    uri: "http://b".into()
                },
                Hyperlink {
                    start_col: 7,
                    end_col: 8,
                    uri: "http://b".into()
                },
            ]
        );
        assert_eq!(line.zerowidth, [(5, "\u{301}".to_owned())]);
    }

    #[test]
    fn oversized_osc8_target_leaves_its_text_visible() {
        let mut term = terminal(16, 1);
        let allowed = format!("https://example.test/{}", "a".repeat(4075));
        let oversized = format!("{allowed}é");
        feed(
            &mut term,
            format!("\x1b]8;;{allowed}\x1b\\ok\x1b]8;;{oversized}\x1b\\plain\x1b]8;;\x1b\\")
                .as_bytes(),
        );
        let frames = build(&term, &id(), &mut None);
        let line = &frames[0].lines[0];
        assert_eq!(text(line), "okplain");
        assert_eq!(line.links.len(), 1);
        assert_eq!(line.links[0].uri, allowed);
        assert_eq!(line.links[0].end_col, 2);
    }

    #[test]
    fn link_heavy_screen_fits_the_wire_limit_on_every_attachment() {
        use fief_core::protocol::{
            HostMessage, MAX_MESSAGE_BYTES, append_host_message, read_host_message, write_frame,
            write_message,
        };
        use std::io::Write as _;

        let (cols, rows) = (4500, 2);
        let mut term = terminal(cols, rows);
        let suffix = "a".repeat(4080);
        let mut output = Vec::new();
        for index in 0..cols * rows {
            write!(output, "\x1b]8;;https://a/{index}/{suffix}\x1b\\x").unwrap();
        }
        feed(&mut term, &output);
        for _ in 0..2 {
            let frames = build(&term, &id(), &mut None);
            let mut wire = Vec::new();
            let mut original_wire = Vec::new();
            for frame in frames {
                write_frame(&mut original_wire, frame.clone()).unwrap();
                append_host_message(&mut wire, &HostMessage::Frame(frame)).unwrap();
            }
            assert!(wire == original_wire);
            let mut records = wire.as_slice();
            let mut count = 0;
            while !records.is_empty() {
                let header = u32::from_le_bytes(records[..4].try_into().unwrap());
                let len = (header & 0x7fff_ffff) as usize;
                assert!(len <= MAX_MESSAGE_BYTES);
                records = &records[4 + len..];
                count += 1;
            }
            assert!(count > 1);
            let next = HostMessage::Bell { session: id() };
            write_message(&mut original_wire, &next).unwrap();
            append_host_message(&mut wire, &next).unwrap();
            assert!(wire == original_wire);
            let mut reader = wire.as_slice();
            let HostMessage::Frame(frame) = read_host_message(&mut reader).unwrap() else {
                panic!("expected a frame");
            };
            assert!(frame.full);
            assert_eq!(frame.lines[0].links.len(), cols);
            assert_eq!(frame.lines[1].links.len(), cols);
            assert_eq!(read_host_message(&mut reader).unwrap(), next);
            assert!(reader.is_empty());
        }
    }

    #[test]
    fn rows_needing_more_styles_than_a_frame_can_index_are_split() {
        let (cols, rows) = (256, 260);
        let mut term = terminal(cols, rows);
        let mut bytes = Vec::new();
        for index in 0..cols * rows {
            let (r, g, b) = (index >> 16, (index >> 8) & 0xff, index & 0xff);
            bytes.extend_from_slice(format!("\x1b[48;2;{r};{g};{b}m ").as_bytes());
        }
        feed(&mut term, &bytes);
        let frames = build(&term, &id(), &mut None);
        assert_eq!(frames.len(), 2);
        assert!(frames[0].full && !frames[1].full);
        assert!(frames[0].more_parts && !frames[1].more_parts);
        assert_eq!(
            frames.iter().map(|frame| frame.lines.len()).sum::<usize>(),
            rows
        );
        for frame in &frames {
            assert!(frame.styles.len() <= MAX_STYLES);
            assert!(
                frame
                    .lines
                    .iter()
                    .flat_map(|line| &line.cells)
                    .all(|cell| usize::from(cell.style) < frame.styles.len())
            );
        }
        let first = &frames[0];
        assert_eq!(
            first.styles[usize::from(first.lines[0].cells[1].style)].bg,
            Some(1)
        );
    }
}
