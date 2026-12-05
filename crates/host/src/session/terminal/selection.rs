use super::{Emulator, Listener, Session};
use crate::lock;
use alacritty_terminal::{
    grid::{Dimensions, Scroll},
    index::{Boundary, Column, Line, Point, Side},
    selection::{Selection, SelectionType},
    term::{
        Term, TermMode,
        cell::{Cell, Flags, LineLength},
    },
};
use fief_core::protocol::{CellSide, FindStep, SelectAction, SelectionKind, ViewPoint};
use fief_external::terminal_input::{Phase, encode_copy};
use std::ops::{Range, RangeInclusive};
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, PartialEq, Eq)]
struct FindOutcome {
    found: bool,
    display_changed: bool,
}

#[derive(Default)]
struct FindLine {
    text: String,
    spans: Vec<FindSpan>,
}

struct FindSpan {
    offset: usize,
    first: Point,
    last: Point,
}

struct FindPattern<'a> {
    query: &'a [u8],
    prefix_lengths: Vec<usize>,
}

impl<'a> FindPattern<'a> {
    fn new(query: &'a str) -> Self {
        let query = query.as_bytes();
        let mut prefix_lengths = vec![0; query.len()];
        for index in 1..query.len() {
            prefix_lengths[index] = extend_prefix(
                query,
                &prefix_lengths,
                prefix_lengths[index - 1],
                query[index],
            );
        }
        Self {
            query,
            prefix_lengths,
        }
    }

    fn match_offsets<'b>(&'b self, bytes: &'b [u8]) -> impl Iterator<Item = usize> + 'b {
        let mut matched = 0;
        bytes
            .iter()
            .copied()
            .enumerate()
            .filter_map(move |(index, byte)| {
                matched = extend_prefix(self.query, &self.prefix_lengths, matched, byte);
                if matched == self.query.len() {
                    matched = self.prefix_lengths[matched - 1];
                    Some(index + 1 - self.query.len())
                } else {
                    None
                }
            })
    }
}

fn extend_prefix(query: &[u8], prefix_lengths: &[usize], mut matched: usize, byte: u8) -> usize {
    while matched > 0 && query[matched] != byte {
        matched = prefix_lengths[matched - 1];
    }
    matched + usize::from(query[matched] == byte)
}

fn caseless_nfc(chars: impl Iterator<Item = char>) -> impl Iterator<Item = char> {
    chars
        .flat_map(char::to_lowercase)
        .flat_map(|c| {
            c.to_uppercase()
                .map(move |upper| if c == 'ı' { c } else { upper })
        })
        .nfc()
}

fn tab_fill(term: &Term<Listener>, tab: Point, cells: &[Cell]) -> usize {
    let blanks = cells[tab.column.0 + 1..]
        .iter()
        .take_while(|cell| {
            cell.c == ' '
                && !cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        })
        .count();
    let copied = term.bounds_to_string(tab, Point::new(tab.line, tab.column + blanks));
    blanks - copied.matches(' ').count()
}

impl FindLine {
    fn read(&mut self, term: &Term<Listener>, rows: RangeInclusive<i32>, ignore_case: bool) {
        self.text.clear();
        self.spans.clear();
        for line in rows.map(Line) {
            let row = &term.grid()[line];
            let cells = &row[..row.line_length()];
            let mut col = 0;
            while let Some(cell) = cells.get(col) {
                let first = Point::new(line, Column(col));
                col += 1;
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let last = if cell.c == '\t' {
                    col += tab_fill(term, first, cells);
                    Point::new(line, Column(col - 1))
                } else if cell.flags.contains(Flags::WIDE_CHAR)
                    && row[..]
                        .get(col)
                        .is_some_and(|next| next.flags.contains(Flags::WIDE_CHAR_SPACER))
                {
                    Point::new(line, Column(col))
                } else {
                    first
                };
                let marks = cell.zerowidth();
                let has_marks = marks.is_some_and(|marks| !marks.is_empty());
                self.spans.push(FindSpan {
                    offset: self.text.len(),
                    first,
                    last,
                });
                if cell.c.is_ascii() && !has_marks {
                    self.text.push(if ignore_case {
                        cell.c.to_ascii_uppercase()
                    } else {
                        cell.c
                    });
                } else {
                    let chars = std::iter::once(cell.c)
                        .chain(marks.into_iter().flatten().copied())
                        .nfc();
                    if ignore_case {
                        self.text.extend(caseless_nfc(chars));
                    } else {
                        self.text.extend(chars);
                    }
                }
            }
        }
    }

    fn find(
        &self,
        pattern: &FindPattern<'_>,
        candidates: Range<usize>,
        newer: bool,
    ) -> Option<(Point, Point)> {
        let mut first_span = candidates.start;
        let mut after_span = candidates.start;
        let allowed_spans = &self.spans[candidates];
        let len = pattern.query.len();
        let start = allowed_spans.first()?.offset;
        let end = (allowed_spans.last()?.offset + len).min(self.text.len());
        let mut last_match = None;
        for relative in pattern.match_offsets(&self.text.as_bytes()[start..end]) {
            let offset = start + relative;
            if let Some(first) = self.span_boundary(offset, &mut first_span)
                && let Some(after) = self.span_boundary(offset + len, &mut after_span)
            {
                let found = (self.spans[first].first, self.spans[after - 1].last);
                if newer {
                    return Some(found);
                }
                last_match = Some(found);
            }
        }
        last_match
    }

    fn span_boundary(&self, offset: usize, index: &mut usize) -> Option<usize> {
        while let Some(span) = self.spans.get(*index) {
            if span.offset >= offset {
                return (span.offset == offset).then_some(*index);
            }
            *index += 1;
        }
        (offset == self.text.len()).then_some(*index)
    }
}

impl Emulator {
    pub(super) fn select(&mut self, action: SelectAction) -> bool {
        match action {
            SelectAction::Start { kind, at } => {
                let (point, side) = self.grid_point(at);
                let kind = match kind {
                    SelectionKind::Simple => SelectionType::Simple,
                    SelectionKind::Word => SelectionType::Semantic,
                    SelectionKind::Line => SelectionType::Lines,
                };
                self.term.selection = Some(Selection::new(kind, point, side));
                true
            }
            SelectAction::Extend { to } => {
                let (point, side) = self.grid_point(to);
                let Some(selection) = &mut self.term.selection else {
                    return false;
                };
                selection.update(point, side);
                true
            }
            SelectAction::Clear => self.term.selection.take().is_some(),
            SelectAction::All => self.select_all(),
        }
    }

    pub(super) fn selection_text(&self) -> Option<String> {
        let selection = self.term.selection.as_ref()?;
        let range = selection.to_range(&self.term)?;
        let grid = self.term.grid();
        let mut end = range.end;
        let mut text = loop {
            if !grid[end].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                break self.term.bounds_to_string(range.start, end);
            }
            if end == range.start {
                break String::new();
            }
            end = end.sub(grid, Boundary::Grid, 1);
        };
        if selection.ty == SelectionType::Lines {
            text.push('\n');
        }
        Some(text)
    }

    fn find(&mut self, query: &str, step: FindStep) -> FindOutcome {
        if query.is_empty() {
            return FindOutcome {
                found: false,
                display_changed: false,
            };
        }
        let selection_start = self
            .term
            .selection
            .as_ref()
            .and_then(|selection| selection.to_range(&self.term))
            .map(|range| range.start);
        let grid = self.term.grid();
        let offset = grid.display_offset() as i32;
        let Some((first, last)) = self.find_match(query, step, selection_start) else {
            return FindOutcome {
                found: false,
                display_changed: self.select(SelectAction::Clear),
            };
        };

        let mut selection = Selection::new(SelectionType::Simple, first, Side::Left);
        selection.update(last, Side::Right);
        let selection_changed = self.term.selection.as_ref() != Some(&selection);

        let row = first.line.0 + offset;
        let rows = grid.screen_lines() as i32;
        let scroll = if (0..rows).contains(&row) {
            0
        } else {
            (rows / 2 - first.line.0).clamp(0, grid.history_size() as i32) - offset
        };
        if scroll != 0 {
            self.scroll_display(Scroll::Delta(scroll));
        }
        self.term.selection = Some(selection);
        FindOutcome {
            found: true,
            display_changed: selection_changed || scroll != 0,
        }
    }

    fn find_match(
        &self,
        query: &str,
        step: FindStep,
        selected: Option<Point>,
    ) -> Option<(Point, Point)> {
        let mut query: String = query.nfc().collect();
        let ignore_case = !query.chars().any(char::is_uppercase);
        if ignore_case {
            query = caseless_nfc(query.chars()).collect();
        }
        let newer = step == FindStep::Newer;
        let pattern = FindPattern::new(&query);
        let grid = self.term.grid();
        let top = grid.topmost_line().0;
        let bottom = grid.bottommost_line().0;
        let last_column = grid.last_column();
        let offset = grid.display_offset() as i32;
        let (origin, include_origin_in_prefix) = match (step, selected) {
            (FindStep::Older, Some(point)) => (point, false),
            (_, Some(point)) => (point, true),
            (FindStep::Newer, None) => (Point::new(Line(-offset), Column(0)), false),
            (_, None) => (Point::new(Line(bottom - offset), last_column), true),
        };

        let wraps = |row| grid[Line(row)][last_column].flags.contains(Flags::WRAPLINE);
        let line_start = |row| (top..row).rev().find(|&r| !wraps(r)).map_or(top, |r| r + 1);
        let line_end = |row| (row..bottom).find(|&r| !wraps(r)).unwrap_or(bottom);

        let first = line_start(origin.line.0);
        let last = line_end(origin.line.0);
        let mut line = FindLine::default();
        line.read(&self.term, first..=last, ignore_case);
        let split = line.spans.partition_point(|span| {
            span.first < origin || (include_origin_in_prefix && span.first == origin)
        });
        let prefix = 0..split;
        let suffix = split..line.spans.len();
        let (initial, wrapped) = if newer {
            (suffix, prefix)
        } else {
            (prefix, suffix)
        };
        if let Some(found) = line.find(&pattern, initial, newer) {
            return Some(found);
        }

        let wrapped_match = line.find(&pattern, wrapped, newer);
        let older_rows = (top, first - 1);
        let newer_rows = (last + 1, bottom);
        let regions = if newer {
            [newer_rows, older_rows]
        } else {
            [older_rows, newer_rows]
        };
        for (mut first, mut last) in regions {
            while first <= last {
                let rows = if newer {
                    let end = line_end(first);
                    let rows = first..=end;
                    first = end + 1;
                    rows
                } else {
                    let start = line_start(last);
                    let rows = start..=last;
                    last = start - 1;
                    rows
                };
                line.read(&self.term, rows, ignore_case);
                if let Some(found) = line.find(&pattern, 0..line.spans.len(), newer) {
                    return Some(found);
                }
            }
        }
        wrapped_match
    }

    fn select_all(&mut self) -> bool {
        let grid = self.term.grid();
        let first = grid.topmost_line();
        let last = (first.0..=grid.bottommost_line().0)
            .rev()
            .map(Line)
            .find(|&line| grid[line].line_length() != Column(0));
        let Some(last) = last else {
            return self.term.selection.take().is_some();
        };
        let mut selection = Selection::new(
            SelectionType::Simple,
            Point::new(first, Column(0)),
            Side::Left,
        );
        selection.update(Point::new(last, grid.last_column()), Side::Right);
        self.term.selection = Some(selection);
        true
    }

    fn grid_point(&self, at: ViewPoint) -> (Point, Side) {
        let grid = self.term.grid();
        let row = usize::from(at.row).min(grid.screen_lines() - 1) as i32;
        let col = usize::from(at.col).min(grid.columns() - 1);
        let side = match at.side {
            CellSide::Left => Side::Left,
            CellSide::Right => Side::Right,
        };
        (
            Point::new(Line(row - grid.display_offset() as i32), Column(col)),
            side,
        )
    }
}

impl Session {
    pub(crate) fn select(&self, action: SelectAction) {
        let mut emulator = lock(&self.emulator);
        self.mark_interactive(emulator.select(action));
    }

    pub(crate) fn find(&self, query: &str, step: FindStep) -> bool {
        let outcome = lock(&self.emulator).find(query, step);
        if outcome.display_changed {
            self.mark_dirty();
        }
        outcome.found
    }

    pub(crate) fn copy_selection(&self, allow_program_input: bool) -> Option<String> {
        let emulator = lock(&self.emulator);
        let text = emulator.selection_text();
        let mode = *emulator.term.mode();
        if text.is_some()
            || !allow_program_input
            || !mode.intersects(TermMode::MOUSE_MODE)
            || !mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL)
        {
            return text;
        }
        drop(emulator);
        let mode = crate::frame::wire_mode(mode);
        if let Some(mut bytes) = encode_copy(Phase::Press, mode) {
            bytes.extend(encode_copy(Phase::Release, mode).into_iter().flatten());
            self.input(bytes);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::tests::{emulator, process},
        *,
    };
    use fief_core::{protocol::GridSize, theme::Appearance};

    fn at(row: u16, col: u16, side: CellSide) -> ViewPoint {
        ViewPoint { row, col, side }
    }

    fn emulator_with_wrapped_wide_character() -> (Emulator, String) {
        let mut terminal = Emulator::new(
            GridSize {
                cols: 80,
                rows: 5,
                cell_width: 8,
                cell_height: 16,
            },
            10_000,
            Appearance::Dark,
        );
        let prefix = "a".repeat(79);
        process(&mut terminal, format!("Zmarker\r\n{prefix}界").as_bytes());
        (terminal, prefix)
    }

    #[test]
    fn drag_selection_omits_the_wrapped_wide_character_spacer_at_its_end() {
        let (mut terminal, prefix) = emulator_with_wrapped_wide_character();
        terminal.select(SelectAction::Start {
            kind: SelectionKind::Simple,
            at: at(1, 0, CellSide::Left),
        });
        terminal.select(SelectAction::Extend {
            to: at(1, 79, CellSide::Right),
        });
        assert_eq!(terminal.selection_text(), Some(prefix));
    }

    #[test]
    fn line_selection_includes_the_wrapped_wide_character_and_a_line_break() {
        let (mut terminal, prefix) = emulator_with_wrapped_wide_character();
        terminal.select(SelectAction::Start {
            kind: SelectionKind::Line,
            at: at(1, 0, CellSide::Left),
        });
        assert_eq!(terminal.selection_text(), Some(format!("{prefix}界\n")));
    }

    #[test]
    fn selecting_only_the_wrapped_wide_character_spacer_copies_empty_text() {
        let (mut terminal, _) = emulator_with_wrapped_wide_character();
        terminal.select(SelectAction::Start {
            kind: SelectionKind::Simple,
            at: at(1, 79, CellSide::Left),
        });
        terminal.select(SelectAction::Extend {
            to: at(1, 79, CellSide::Right),
        });
        assert_eq!(terminal.selection_text().as_deref(), Some(""));
    }

    #[test]
    fn drag_selection_omits_adjacent_spacers_after_deleting_cells() {
        let (mut terminal, prefix) = emulator_with_wrapped_wide_character();
        process(
            &mut terminal,
            format!("{}界\x1b[3;1H\x1b[79P", "b".repeat(77)).as_bytes(),
        );
        terminal.select(SelectAction::Start {
            kind: SelectionKind::Simple,
            at: at(1, 0, CellSide::Left),
        });
        terminal.select(SelectAction::Extend {
            to: at(2, 0, CellSide::Right),
        });
        assert_eq!(terminal.selection_text(), Some(prefix));
    }

    #[test]
    fn selections_use_the_shown_rows_and_follow_scrolled_output() {
        let mut emulator = emulator();
        let text = Emulator::selection_text;
        process(&mut emulator, b"alpha beta-gamma.txt\r\none\r\ntwo");
        emulator.select(SelectAction::Start {
            kind: SelectionKind::Word,
            at: at(0, 8, CellSide::Left),
        });
        assert_eq!(text(&emulator).as_deref(), Some("beta-gamma.txt"));
        emulator.select(SelectAction::Extend {
            to: at(1, 2, CellSide::Right),
        });
        assert_eq!(text(&emulator).as_deref(), Some("beta-gamma.txt\none"));

        process(
            &mut emulator,
            b"\r\nthree\r\nfour\r\nfive\r\nsix\r\nabcdefghijklmnopqrstuvwxyz",
        );
        assert_eq!(text(&emulator).as_deref(), Some("beta-gamma.txt\none"));

        emulator.select(SelectAction::Start {
            kind: SelectionKind::Line,
            at: at(4, 3, CellSide::Right),
        });
        assert_eq!(
            text(&emulator).as_deref(),
            Some("abcdefghijklmnopqrstuvwxyz\n")
        );

        emulator.term.scroll_display(Scroll::Delta(2));
        emulator.select(SelectAction::Start {
            kind: SelectionKind::Simple,
            at: at(0, 0, CellSide::Left),
        });
        emulator.select(SelectAction::Extend {
            to: at(1, 2, CellSide::Right),
        });
        assert_eq!(text(&emulator).as_deref(), Some("two\nthr"));
        emulator.select(SelectAction::Extend {
            to: at(1, 4, CellSide::Right),
        });
        assert_eq!(text(&emulator).as_deref(), Some("two\nthree"));
        emulator.select(SelectAction::Extend {
            to: at(99, 99, CellSide::Right),
        });
        assert_eq!(
            text(&emulator).as_deref(),
            Some("two\nthree\nfour\nfive\nsix")
        );

        emulator.select(SelectAction::Clear);
        assert_eq!(text(&emulator), None);
    }

    #[track_caller]
    fn found_at(terminal: &mut Emulator, query: &str, step: FindStep, line: i32, col: usize) {
        assert!(terminal.find(query, step).found, "{step:?} {query:?}");
        let start = terminal
            .term
            .selection
            .as_ref()
            .and_then(|selection| selection.to_range(&terminal.term))
            .unwrap()
            .start;
        assert_eq!(
            start,
            Point::new(Line(line), Column(col)),
            "{step:?} {query:?}"
        );
    }

    #[test]
    fn find_starts_at_the_view_and_steps_in_both_directions_with_wraparound() {
        let mut terminal = emulator();
        process(
            &mut terminal,
            b"foo\r\none\r\nfoo foo\r\nthree\r\nquatre\r\nfive\r\nfoo",
        );
        terminal.term.scroll_display(Scroll::Top);
        found_at(&mut terminal, "fo", FindStep::Refine, 0, 4);
        found_at(&mut terminal, "foo", FindStep::Refine, 0, 4);
        for (line, col) in [(0, 0), (-2, 0), (4, 0), (0, 4)] {
            found_at(&mut terminal, "foo", FindStep::Older, line, col);
        }
        for (line, col) in [(4, 0), (-2, 0), (0, 0), (0, 4)] {
            found_at(&mut terminal, "foo", FindStep::Newer, line, col);
        }
        terminal.select(SelectAction::Clear);
        terminal.term.scroll_display(Scroll::Bottom);
        found_at(&mut terminal, "foo", FindStep::Newer, 0, 0);
    }

    #[test]
    fn find_steps_by_match_start_even_when_matches_overlap() {
        let mut terminal = emulator();
        process(&mut terminal, b"aaaa");
        for (step, col) in [
            (FindStep::Refine, 2),
            (FindStep::Older, 1),
            (FindStep::Older, 0),
            (FindStep::Older, 2),
            (FindStep::Newer, 0),
            (FindStep::Newer, 1),
            (FindStep::Newer, 2),
        ] {
            found_at(&mut terminal, "aa", step, 0, col);
            assert_eq!(terminal.selection_text().as_deref(), Some("aa"));
        }
    }

    #[test]
    fn an_empty_query_keeps_the_selection_but_a_miss_clears_it_without_scrolling() {
        let mut terminal = emulator();
        process(&mut terminal, b"old\r\none\r\ntwo\r\nthree\r\nfour\r\nfive");
        found_at(&mut terminal, "old", FindStep::Refine, -1, 0);
        let offset = terminal.term.grid().display_offset();
        assert_eq!(
            terminal.find("", FindStep::Refine),
            FindOutcome {
                found: false,
                display_changed: false,
            }
        );
        assert_eq!(terminal.selection_text().as_deref(), Some("old"));
        assert_eq!(
            terminal.find("missing", FindStep::Refine),
            FindOutcome {
                found: false,
                display_changed: true,
            }
        );
        assert_eq!(terminal.selection_text(), None);
        assert_eq!(terminal.term.grid().display_offset(), offset);
    }

    #[test]
    fn find_treats_regex_characters_literally_and_uses_smart_case() {
        let mut terminal = emulator();
        process(&mut terminal, b"abc [x](y)*\\\r\nMiXeD mixed");
        assert!(!terminal.find("a.c", FindStep::Refine).found);
        found_at(&mut terminal, "[x](y)*\\", FindStep::Refine, 0, 4);
        assert_eq!(terminal.selection_text().as_deref(), Some("[x](y)*\\"));
        found_at(&mut terminal, "mixed", FindStep::Refine, 1, 6);
        found_at(&mut terminal, "mixed", FindStep::Older, 1, 0);
        assert_eq!(terminal.selection_text().as_deref(), Some("MiXeD"));
        assert!(!terminal.find("Mixed", FindStep::Refine).found);
        found_at(&mut terminal, "MiXeD", FindStep::Refine, 1, 0);
    }

    #[test]
    fn find_ignores_case_for_both_forms_of_lowercase_sigma() {
        let mut terminal = emulator();
        process(&mut terminal, "ΟΣ\r\nος".as_bytes());
        for query in ["ος", "οσ"] {
            terminal.select(SelectAction::Clear);
            terminal.term.scroll_display(Scroll::Top);
            found_at(&mut terminal, query, FindStep::Newer, 0, 0);
            assert_eq!(terminal.selection_text().as_deref(), Some("ΟΣ"));
            found_at(&mut terminal, query, FindStep::Newer, 1, 0);
            assert_eq!(terminal.selection_text().as_deref(), Some("ος"));
        }
    }

    #[test]
    fn find_keeps_dotless_i_distinct_when_ignoring_case() {
        let mut terminal = emulator();
        process(&mut terminal, "fıle".as_bytes());
        assert!(!terminal.find("file", FindStep::Refine).found);
        found_at(&mut terminal, "fıle", FindStep::Refine, 0, 0);

        process(&mut terminal, b"\r\nFILE");
        found_at(&mut terminal, "file", FindStep::Refine, 1, 0);
        assert_eq!(terminal.selection_text().as_deref(), Some("FILE"));
    }

    #[test]
    fn find_ignores_case_for_letters_with_combining_marks() {
        let mut terminal = emulator();
        let output = "J\u{30C}";
        process(&mut terminal, output.as_bytes());
        found_at(&mut terminal, "ǰ", FindStep::Refine, 0, 0);
        assert_eq!(terminal.selection_text().as_deref(), Some(output));
    }

    #[test]
    fn find_compares_spaces_after_a_tab_literally() {
        let mut terminal = emulator();
        process(&mut terminal, b"a\tb");
        found_at(&mut terminal, "a\tb", FindStep::Refine, 0, 0);
        assert_eq!(terminal.selection_text().as_deref(), Some("a\tb"));
        assert!(!terminal.find("a\t  b", FindStep::Refine).found);
    }

    #[test]
    fn find_preserves_spaces_at_and_after_a_tab_stop() {
        for (output, tab_start, stop, line) in [
            (&b"\t  b"[..], 0, 8, "\t  b"),
            (&b"\x1b[3g\x1b[1;5H\x1bH\x1b[1;1Ha\t  b"[..], 1, 4, "a\t  b"),
        ] {
            let mut terminal = emulator();
            process(&mut terminal, output);
            found_at(&mut terminal, "  b", FindStep::Refine, 0, stop);
            assert_eq!(terminal.selection_text().as_deref(), Some("  b"));

            found_at(&mut terminal, "\t", FindStep::Refine, 0, tab_start);
            let range = terminal
                .term
                .selection
                .as_ref()
                .unwrap()
                .to_range(&terminal.term)
                .unwrap();
            assert_eq!(range.end, Point::new(Line(0), Column(stop - 1)));
            assert_eq!(terminal.selection_text().as_deref(), Some("\t"));

            found_at(&mut terminal, line, FindStep::Refine, 0, 0);
            assert_eq!(terminal.selection_text().as_deref(), Some(line));
        }
    }

    #[test]
    fn find_matches_copied_parts_of_the_whole_line_text() {
        let mut terminal = emulator();
        let line = "x\t  yz";
        process(&mut terminal, line.as_bytes());
        for start in 0..terminal.size.cols {
            for end in start..terminal.size.cols {
                terminal.select(SelectAction::Start {
                    kind: SelectionKind::Simple,
                    at: at(0, start, CellSide::Left),
                });
                terminal.select(SelectAction::Extend {
                    to: at(0, end, CellSide::Right),
                });
                let copied = terminal.selection_text().unwrap();
                if copied.is_empty() {
                    continue;
                }
                let found = terminal.find(&copied, FindStep::Refine).found;
                assert_eq!(
                    found,
                    line.contains(&copied),
                    "columns {start}..={end}: {copied:?}"
                );
                if found {
                    assert_eq!(terminal.selection_text().as_deref(), Some(copied.as_str()));
                }
            }
        }
    }

    #[test]
    fn find_matches_text_copied_from_a_line_with_a_tab() {
        for output in ["\tmodified:   a.rs", "\t   a.rs"] {
            let mut terminal = emulator();
            process(&mut terminal, output.as_bytes());
            terminal.select(SelectAction::Start {
                kind: SelectionKind::Line,
                at: at(0, 0, CellSide::Left),
            });
            let copied = terminal.selection_text().unwrap();
            let query = copied.strip_suffix('\n').unwrap();
            assert_eq!(query, output);
            found_at(&mut terminal, query, FindStep::Refine, 0, 0);
            assert_eq!(terminal.selection_text().as_deref(), Some(query));
        }
    }

    #[test]
    fn find_preserves_a_combining_mark_copied_with_a_tab() {
        let mut terminal = emulator();
        process(&mut terminal, "\t\x1b[1;2H\u{301}\x1b[1;9Hb".as_bytes());
        terminal.select(SelectAction::Start {
            kind: SelectionKind::Line,
            at: at(0, 0, CellSide::Left),
        });
        let copied = terminal.selection_text().unwrap();
        let query = copied.strip_suffix('\n').unwrap();
        assert_eq!(query, "\t\u{301}b");
        found_at(&mut terminal, query, FindStep::Refine, 0, 0);
        assert_eq!(terminal.selection_text().as_deref(), Some(query));
    }

    #[test]
    fn find_preserves_a_combining_mark_on_a_space_at_a_tab_stop() {
        let mut terminal = emulator();
        process(&mut terminal, "\t \u{301}b".as_bytes());
        terminal.select(SelectAction::Start {
            kind: SelectionKind::Line,
            at: at(0, 0, CellSide::Left),
        });
        let copied = terminal.selection_text().unwrap();
        let query = copied.strip_suffix('\n').unwrap();
        assert_eq!(query, "\t \u{301}b");
        found_at(&mut terminal, query, FindStep::Refine, 0, 0);
        assert_eq!(terminal.selection_text().as_deref(), Some(query));
    }

    #[test]
    fn find_selects_a_wide_character_with_or_without_its_spacer() {
        let mut terminal = emulator();
        process(&mut terminal, "界".as_bytes());
        found_at(&mut terminal, "界", FindStep::Refine, 0, 0);
        let range = terminal
            .term
            .selection
            .as_ref()
            .unwrap()
            .to_range(&terminal.term)
            .unwrap();
        assert_eq!(range.end, Point::new(Line(0), Column(1)));

        process(&mut terminal, b"x\x1b[1;2H\x1b[P");
        found_at(&mut terminal, "界", FindStep::Refine, 0, 0);
        assert_eq!(terminal.selection_text().as_deref(), Some("界"));
    }

    #[test]
    fn find_selects_soft_wrapped_and_wide_text_for_copying() {
        let mut terminal = emulator();
        process(
            &mut terminal,
            "012345678901234567wrap\r\n한글 界界".as_bytes(),
        );
        found_at(&mut terminal, "wrap", FindStep::Refine, 0, 18);
        assert_eq!(terminal.selection_text().as_deref(), Some("wrap"));
        found_at(&mut terminal, "한글", FindStep::Newer, 2, 0);
        assert_eq!(terminal.selection_text().as_deref(), Some("한글"));
        found_at(&mut terminal, "界", FindStep::Newer, 2, 5);
        found_at(&mut terminal, "界", FindStep::Refine, 2, 5);
        found_at(&mut terminal, "界", FindStep::Newer, 2, 7);
        found_at(&mut terminal, "界", FindStep::Older, 2, 5);
        assert_eq!(terminal.selection_text().as_deref(), Some("界"));
    }

    #[test]
    fn a_wrapped_wide_match_starts_on_the_row_with_the_glyph() {
        let mut terminal = emulator();
        let output = format!("界\r\n1\r\n2\r\n3\r\n{}界y\r\nlast", "a".repeat(19));
        process(&mut terminal, output.as_bytes());
        terminal.term.scroll_display(Scroll::Top);
        found_at(&mut terminal, "界", FindStep::Refine, -2, 0);
        found_at(&mut terminal, "界", FindStep::Newer, 3, 0);
        assert_eq!(terminal.selection_text().as_deref(), Some("界"));
        found_at(&mut terminal, "界y", FindStep::Refine, 3, 0);
        assert_eq!(terminal.selection_text().as_deref(), Some("界y"));
        found_at(&mut terminal, "界", FindStep::Older, -2, 0);
    }

    #[test]
    fn find_misses_at_the_wrap_before_a_wide_character() {
        let mut terminal = emulator();
        let output = format!("0\r\n1\r\n2\r\n3\r\n{}界\r\nlast", "a".repeat(19));
        process(&mut terminal, output.as_bytes());
        terminal.term.scroll_display(Scroll::Top);
        assert!(!terminal.find("x", FindStep::Refine).found);

        for step in [FindStep::Older, FindStep::Newer] {
            found_at(&mut terminal, "界", FindStep::Refine, 3, 0);
            assert!(!terminal.find("x", step).found, "{step:?}");
        }
    }

    #[test]
    fn find_matches_canonical_accents_and_copies_the_original_text() {
        let mut terminal = emulator();
        let output = "e\u{301}x";
        process(&mut terminal, output.as_bytes());
        for query in [output, "éx"] {
            found_at(&mut terminal, query, FindStep::Refine, 0, 0);
            assert_eq!(terminal.selection_text().as_deref(), Some(output));
        }
        assert!(!terminal.find("ex", FindStep::Refine).found);
    }

    #[test]
    fn find_matches_decomposed_hangul_by_syllable() {
        let mut terminal = emulator();
        let output = "\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}";
        process(&mut terminal, output.as_bytes());
        for query in ["한글", output] {
            found_at(&mut terminal, query, FindStep::Refine, 0, 0);
            assert_eq!(terminal.selection_text().as_deref(), Some(output));
        }
        assert!(!terminal.find("\u{1112}", FindStep::Refine).found);
    }

    #[test]
    fn find_requires_the_whole_cell_with_a_noncomposing_mark() {
        let mut terminal = emulator();
        process(&mut terminal, "x\u{301}y".as_bytes());
        assert!(!terminal.find("x", FindStep::Refine).found);
        assert!(!terminal.find("\u{301}y", FindStep::Refine).found);
        found_at(&mut terminal, "x\u{301}", FindStep::Refine, 0, 0);
        assert_eq!(terminal.selection_text().as_deref(), Some("x\u{301}"));
    }

    #[test]
    fn find_skips_overlapping_matches_that_end_inside_a_cell() {
        let mut terminal = emulator();
        process(
            &mut terminal,
            "x\u{301}x\u{301}xx\u{301}x\u{301}".as_bytes(),
        );
        for step in [FindStep::Newer, FindStep::Refine] {
            terminal.select(SelectAction::Clear);
            found_at(&mut terminal, "x\u{301}x", step, 0, 1);
            assert_eq!(terminal.selection_text().as_deref(), Some("x\u{301}x"));
        }
    }

    #[test]
    fn find_steps_past_partial_cells_in_both_directions() {
        let mut terminal = emulator();
        process(&mut terminal, "x\u{301}xx\u{301}x".as_bytes());
        for (step, col) in [
            (FindStep::Newer, 1),
            (FindStep::Newer, 3),
            (FindStep::Older, 1),
        ] {
            found_at(&mut terminal, "x", step, 0, col);
            assert_eq!(terminal.selection_text().as_deref(), Some("x"));
        }
    }

    #[test]
    fn find_matches_a_space_between_words_but_not_row_padding() {
        let mut terminal = emulator();
        process(&mut terminal, b"foo");
        assert!(!terminal.find("foo ", FindStep::Refine).found);
        process(&mut terminal, b" bar");
        found_at(&mut terminal, "foo ", FindStep::Refine, 0, 0);
        assert_eq!(terminal.selection_text().as_deref(), Some("foo "));
    }

    #[test]
    fn find_centers_an_offscreen_match_and_preserves_the_offset_for_visible_matches() {
        let mut terminal = emulator();
        process(
            &mut terminal,
            b"oldest\r\n1\r\n2\r\ncenter\r\n4\r\nvisible\r\n6\r\n7\r\n8\r\n9\r\n10",
        );
        found_at(&mut terminal, "center", FindStep::Refine, -3, 0);
        assert_eq!(terminal.term.grid().display_offset(), 5);
        found_at(&mut terminal, "visible", FindStep::Newer, -1, 0);
        assert_eq!(terminal.term.grid().display_offset(), 5);
        found_at(&mut terminal, "oldest", FindStep::Refine, -6, 0);
        assert_eq!(terminal.term.grid().display_offset(), 6);
    }

    #[test]
    fn find_uses_only_the_active_alternate_screen() {
        let mut terminal = emulator();
        process(&mut terminal, b"history\r\n1\r\n2\r\n3\r\n4\r\nprimary");
        process(&mut terminal, b"\x1b[?1049h\x1b[Halternate");
        assert!(!terminal.find("history", FindStep::Refine).found);
        assert!(!terminal.find("primary", FindStep::Refine).found);
        found_at(&mut terminal, "alternate", FindStep::Refine, 0, 0);
        process(&mut terminal, b"\x1b[?1049l");
        found_at(&mut terminal, "history", FindStep::Refine, -1, 0);
    }

    #[test]
    fn select_all_copies_history_and_screen_without_scrolling_or_trailing_blank_rows() {
        let mut terminal = emulator();
        process(&mut terminal, b"oldest\r\nsecond\r\nthird\r\nlast\r\n\r\n");
        terminal.term.scroll_display(Scroll::Top);
        let offset = terminal.term.grid().display_offset();
        assert!(offset > 0);

        assert!(terminal.select(SelectAction::All));
        assert_eq!(
            terminal.selection_text().as_deref(),
            Some("oldest\nsecond\nthird\nlast")
        );
        assert_eq!(terminal.term.grid().display_offset(), offset);
    }

    #[test]
    fn select_all_includes_output_when_only_history_has_text() {
        let mut terminal = emulator();
        process(&mut terminal, b"history\r\n\r\n\r\n\r\n\r\n");
        assert!(terminal.select(SelectAction::All));
        assert_eq!(terminal.selection_text().as_deref(), Some("history"));
    }

    #[test]
    fn select_all_omits_the_spacer_of_an_erased_wrapped_wide_character() {
        let mut terminal = Emulator::new(
            GridSize {
                cols: 80,
                rows: 5,
                cell_width: 8,
                cell_height: 16,
            },
            10_000,
            Appearance::Dark,
        );
        let prefix = format!("X\n{}", "a".repeat(79));
        process(
            &mut terminal,
            format!("X\r\n{}界", "a".repeat(79)).as_bytes(),
        );
        assert!(terminal.select(SelectAction::All));
        assert_eq!(terminal.selection_text(), Some(format!("{prefix}界")));

        process(&mut terminal, b"\r\x1b[2K");
        assert!(terminal.select(SelectAction::All));
        assert_eq!(terminal.selection_text(), Some(prefix));
    }

    #[test]
    fn select_all_removes_an_existing_selection_when_the_terminal_is_blank() {
        let mut terminal = emulator();
        terminal.select(SelectAction::Start {
            kind: SelectionKind::Line,
            at: at(0, 0, CellSide::Left),
        });
        assert!(terminal.selection_text().is_some());
        assert!(terminal.select(SelectAction::All));
        assert_eq!(terminal.selection_text(), None);
        assert!(!terminal.select(SelectAction::All));
    }
}
