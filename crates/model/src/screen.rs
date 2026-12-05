use std::{
    collections::HashMap,
    ffi::OsString,
    io,
    ops::{Range, RangeInclusive},
    path::{Path, PathBuf},
};

use fief_core::protocol::TerminalMode;
use fief_core::{
    protocol::{
        Cursor, Frame, Hyperlink, LineWrap, MAX_LINK_BYTES, SelectionSpan, Style, style_flags,
    },
    theme::{MIN_TEXT_CONTRAST, Theme, contrast_ratio},
};

use fief_external::file_uri::{is_file_uri, local_file_uri_path};
use fief_external::terminal_input::CellPosition;

const MAX_PATH_NEIGHBORS: usize = 6;
const MAX_JOINED_PATH_LINES: usize = 8;
const MAX_PATH_BRACKET_LAYERS: usize = 2;
const MAX_PATH_COMPONENT_LEN: usize = 255;
const TRAILING_PUNCTUATION: [char; 4] = ['.', ',', ';', ':'];
const PATH_OPEN_BRACKETS: &[u8; 4] = b"([{<";
const PATH_CLOSE_BRACKETS: &[u8; 4] = b")]}>";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScreenLink {
    Url { url: String, spans: Vec<LinkSpan> },
    Paths(PathCandidates),
}

pub struct LinkHit {
    pub target: Option<ScreenLink>,
    pub rows: RangeInclusive<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkSpan {
    pub row: u16,
    pub cols: Range<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathCandidate {
    pub path: PathBuf,
    pub spans: Vec<LinkSpan>,
}

struct PathMatch {
    path: PathBuf,
    bytes: Range<usize>,
    source: Range<usize>,
}

#[derive(Default)]
struct PathMatches {
    paths: Vec<PathMatch>,
    unfinished_word: Option<Range<usize>>,
}

impl PathMatches {
    fn reaches_end(&self, content: &Range<usize>, before: bool, after: bool) -> bool {
        self.paths
            .iter()
            .map(|path| &path.source)
            .chain(&self.unfinished_word)
            .any(|source| {
                (before && source.start == content.start) || (after && source.end == content.end)
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathCandidates {
    joined: Option<JoinedLines>,
    fragments: Vec<PathCandidate>,
}

impl PathCandidates {
    pub fn resolve<T>(
        &self,
        cwd: Option<&Path>,
        home: &Path,
        mut lookup: impl FnMut(&Path) -> io::Result<T>,
        is_current: impl Fn() -> bool,
    ) -> Option<(PathCandidate, T)> {
        let mut checked = HashMap::<OsString, io::Result<T>>::new();
        let mut lookup_once = |path: &Path| {
            let result = checked
                .entry(path.as_os_str().to_owned())
                .or_insert_with(|| lookup(path));
            match result {
                Ok(_) => Ok(()),
                Err(error) => Err(error
                    .raw_os_error()
                    .map_or_else(|| error.kind().into(), io::Error::from_raw_os_error)),
            }
        };
        let mut resolve = |mut candidate: PathCandidate| {
            candidate.path = resolve_file_path(&candidate.path, cwd, home)?;
            Some(candidate)
        };
        if let Some(joined) = &self.joined {
            let max_lines = joined.lines.len().min(MAX_JOINED_PATH_LINES);
            for line_count in (2..=max_lines).rev() {
                if let Some((found, ())) = select_unique_path(
                    joined
                        .variants(line_count)
                        .take_while(|_| is_current())
                        .flatten()
                        .take_while(|_| is_current())
                        .filter_map(&mut resolve),
                    &mut lookup_once,
                )
                .ok()?
                {
                    return is_current().then(|| {
                        let value = checked.remove(found.path.as_os_str()).unwrap().unwrap();
                        (found, value)
                    });
                }
                if !is_current() {
                    return None;
                }
            }
        }
        let (found, ()) = select_unique_path(
            self.fragments
                .iter()
                .take_while(|_| is_current())
                .cloned()
                .filter_map(resolve),
            lookup_once,
        )
        .ok()??;
        is_current().then(|| {
            let value = checked.remove(found.path.as_os_str()).unwrap().unwrap();
            (found, value)
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct JoinedLines {
    lines: Vec<JoinedLine>,
    hit_line: usize,
    hit_line_is_single_word: bool,
    hit: CellPosition,
    broken_before: bool,
    broken_after: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct JoinedLine {
    text: String,
    cells: Vec<(usize, LinkSpan)>,
    relative_start: Option<usize>,
    hidden: Vec<usize>,
}

struct EdgeWord {
    last_row: u16,
    width: usize,
    last_col: u16,
    bytes: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScreenCell {
    pub ch: char,
    pub style: Style,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub cells: Vec<ScreenCell>,
    pub zerowidth: Vec<(u16, String)>,
    wrap: LineWrap,
    links: Vec<Hyperlink>,
    paint_revision: u64,
}

impl Row {
    pub fn paint_revision(&self) -> u64 {
        self.paint_revision
    }

    pub fn marks_at(&self, col: u16) -> impl Iterator<Item = &(u16, String)> {
        let start = self.zerowidth.partition_point(|(at, _)| *at < col);
        self.zerowidth[start..]
            .iter()
            .take_while(move |(at, _)| *at == col)
    }

    fn link_cells(&self) -> &[ScreenCell] {
        let end = self
            .cells
            .len()
            .saturating_sub(usize::from(self.wrap == LineWrap::BeforeWideChar));
        &self.cells[..end]
    }

    fn append_cell_text(&self, col: u16, text: &mut String) {
        text.push(self.cells[usize::from(col)].ch);
        if let Ok(at) = self.zerowidth.binary_search_by_key(&col, |&(col, _)| col) {
            text.push_str(&self.zerowidth[at].1);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LinkText {
    text: String,
    cells: Vec<(usize, LinkSpan)>,
    hit: usize,
    relative_start: usize,
    starts_at_line_boundary: bool,
    ends_at_line_boundary: bool,
    hidden: Vec<usize>,
}

impl LinkText {
    fn is_complete(&self) -> bool {
        self.starts_at_line_boundary && self.ends_at_line_boundary
    }

    fn byte_at_cell(&self, index: usize) -> usize {
        self.cells.get(index).map_or(self.text.len(), |&(at, _)| at)
    }

    fn hidden_before_hit(&self) -> Option<usize> {
        let before = self.hidden.partition_point(|&at| at < self.hit);
        self.hidden[..before].last().copied()
    }

    fn hidden_after_hit(&self) -> Option<usize> {
        let before = self.hidden.partition_point(|&at| at < self.hit);
        self.hidden.get(before).copied()
    }

    fn spans(&self, bytes: Range<usize>) -> Vec<LinkSpan> {
        let start = self.cells.partition_point(|(at, _)| *at < bytes.start);
        let mut spans: Vec<LinkSpan> = Vec::new();
        for (_, cell) in self.cells[start..]
            .iter()
            .take_while(|(at, _)| *at < bytes.end)
        {
            if let Some(last) = spans.last_mut()
                && last.row == cell.row
            {
                last.cols.end = cell.cols.end;
            } else {
                spans.push(cell.clone());
            }
        }
        spans
    }

    fn candidate(&self, matched: PathMatch) -> PathCandidate {
        PathCandidate {
            path: matched.path,
            spans: self.spans(matched.bytes),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenColors {
    pub background: u32,
    pub foreground: u32,
    pub cursor: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Screen {
    pub cols: u16,
    pub rows: Vec<Row>,
    pub cursor: Option<Cursor>,
    pub mode: TerminalMode,
    pub display_offset: u32,
    pub history_size: u32,
    first_row_continues: bool,
    cwd_change_line: u32,
    cwd: Option<PathBuf>,
    colors: Option<ScreenColors>,
    pub selection: Option<SelectionSpan>,
    pub has_selection: bool,
    paint_revision: u64,
}

pub struct FrameChanges {
    pub visible: bool,
    pub cwd: bool,
    pub viewport_moved: bool,
    link_context: bool,
    first_row_wrap_changed: bool,
    relative_rows_changed: Range<u32>,
    link_rows: Vec<u16>,
}

impl FrameChanges {
    pub fn links_changed(&self, rows: &RangeInclusive<u16>) -> bool {
        self.link_context
            || (self.first_row_wrap_changed && rows.contains(&0))
            || (!self.relative_rows_changed.is_empty()
                && u32::from(*rows.start()) < self.relative_rows_changed.end
                && self.relative_rows_changed.start <= u32::from(*rows.end()))
            || self.link_rows.iter().any(|row| rows.contains(row))
    }
}

impl Screen {
    fn relative_path_start(history_size: u32, offset: u32, cwd_change: u32, rows: u16) -> u32 {
        cwd_change
            .saturating_sub(history_size.saturating_sub(offset))
            .min(u32::from(rows))
    }

    pub fn can_autoscroll(&self, lines: i32) -> bool {
        !self.mode.contains(TerminalMode::ALT_SCREEN)
            && if lines > 0 {
                self.display_offset < self.history_size
            } else {
                lines < 0 && self.display_offset > 0
            }
    }

    pub fn colors(&self, theme: &Theme) -> ScreenColors {
        match self.colors {
            Some(colors) => colors,
            None => ScreenColors {
                background: theme.terminal_background,
                foreground: theme.terminal_foreground,
                cursor: theme.cursor,
            },
        }
    }

    pub fn apply(&mut self, frame: Frame) -> Result<FrameChanges, String> {
        let style_count = frame.styles.len();
        if let Some(line) = frame.lines.iter().find(|line| {
            line.row >= frame.rows
                || line
                    .cells
                    .iter()
                    .any(|cell| usize::from(cell.style) >= style_count)
        }) {
            return Err(format!("host sent an invalid frame row {}", line.row));
        }
        let resized = frame.cols != self.cols || usize::from(frame.rows) != self.rows.len();
        let colors = ScreenColors {
            background: frame.background,
            foreground: frame.foreground,
            cursor: frame.cursor_color,
        };
        let viewport_moved = frame.display_offset != self.display_offset;
        let cwd_changed = self.cwd != frame.cwd;
        let previous_relative_row = Self::relative_path_start(
            self.history_size,
            self.display_offset,
            self.cwd_change_line,
            frame.rows,
        );
        let relative_row = Self::relative_path_start(
            frame.history_size,
            frame.display_offset,
            frame.cwd_change_line,
            frame.rows,
        );
        let mut changes = FrameChanges {
            visible: resized
                || self.cursor != frame.cursor
                || self.colors != Some(colors)
                || self.selection != frame.selection
                || viewport_moved
                || (frame.display_offset != 0 && self.history_size != frame.history_size),
            cwd: cwd_changed,
            viewport_moved: viewport_moved || resized,
            link_context: resized || cwd_changed,
            first_row_wrap_changed: self.first_row_continues != frame.first_row_continues,
            relative_rows_changed: previous_relative_row.min(relative_row)
                ..previous_relative_row.max(relative_row),
            link_rows: Vec::new(),
        };
        let mut supplied = (frame.full || resized).then(|| vec![false; usize::from(frame.rows)]);
        self.cols = frame.cols;
        self.rows.resize_with(usize::from(frame.rows), Row::default);
        self.cursor = frame.cursor;
        self.mode = frame.mode;
        self.display_offset = frame.display_offset;
        self.history_size = frame.history_size;
        self.first_row_continues = frame.first_row_continues;
        self.cwd_change_line = frame.cwd_change_line;
        self.cwd = frame.cwd;
        self.colors = Some(colors);
        self.selection = frame.selection;
        self.has_selection = frame.has_selection;
        const LINK_FLAGS: u16 = style_flags::HIDDEN | style_flags::WIDE | style_flags::WIDE_SPACER;
        for mut line in frame.lines {
            if !line.zerowidth.is_sorted_by_key(|(col, _)| *col) {
                line.zerowidth.sort_by_key(|(col, _)| *col);
            }
            let index = usize::from(line.row);
            if let Some(supplied) = &mut supplied {
                supplied[index] = true;
            }
            let row = &mut self.rows[index];
            let mut text_changed =
                row.cells.len() != line.cells.len() || row.zerowidth != line.zerowidth;
            let mut paint_changed = text_changed;
            let incoming = line.cells.into_iter().map(|cell| ScreenCell {
                ch: cell.ch,
                style: frame.styles[usize::from(cell.style)],
            });
            let common = row.cells.len().min(incoming.len());
            let mut incoming = incoming;
            for (previous, cell) in row.cells[..common].iter_mut().zip(&mut incoming) {
                if *previous != cell {
                    paint_changed = true;
                    text_changed |= previous.ch != cell.ch
                        || (previous.style.flags ^ cell.style.flags) & LINK_FLAGS != 0;
                    *previous = cell;
                }
            }
            row.cells.truncate(common);
            row.cells.extend(incoming);
            if paint_changed {
                self.paint_revision += 1;
                row.paint_revision = self.paint_revision;
                row.zerowidth = line.zerowidth;
                changes.visible = true;
            }
            if text_changed || row.wrap != line.wrap || row.links != line.links {
                changes.link_rows.push(line.row);
                row.links = line.links;
                row.wrap = line.wrap;
            }
        }
        if let Some(supplied) = supplied {
            for (index, (row, supplied)) in self.rows.iter_mut().zip(supplied).enumerate() {
                if supplied {
                    continue;
                }
                if !row.cells.is_empty() || !row.zerowidth.is_empty() {
                    row.cells.clear();
                    row.zerowidth.clear();
                    row.paint_revision = 0;
                    changes.visible = true;
                    changes.link_rows.push(index as u16);
                } else if row.wrap != LineWrap::None || !row.links.is_empty() {
                    changes.link_rows.push(index as u16);
                }
                row.wrap = LineWrap::None;
                row.links.clear();
            }
        }
        Ok(changes)
    }

    pub fn cwd(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    fn osc8_link_at(&self, row: u16, col: u16) -> Option<&Hyperlink> {
        let row = self.rows.get(usize::from(row))?;
        row.links
            .iter()
            .find(|link| (link.start_col..link.end_col).contains(&col))
    }

    pub fn link_at(&self, row: u16, col: u16) -> LinkHit {
        let mut rows = row..=row;
        let target = self.find_link_at(row, col, &mut rows);
        LinkHit { target, rows }
    }

    fn find_link_at(
        &self,
        row: u16,
        col: u16,
        rows: &mut RangeInclusive<u16>,
    ) -> Option<ScreenLink> {
        let cells = self.rows.get(usize::from(row))?.link_cells();
        let cell = cells.get(usize::from(col))?;
        let col = if cell.style.flags & style_flags::WIDE_SPACER != 0 {
            let lead = col.checked_sub(1)?;
            if cells[usize::from(lead)].style.flags & style_flags::WIDE == 0 {
                return None;
            }
            lead
        } else {
            col
        };
        if (cell.style.flags | cells[usize::from(col)].style.flags) & style_flags::HIDDEN != 0 {
            return None;
        }
        if let Some(link) = self.osc8_link_at(row, col) {
            let uri = &link.uri;
            let spans = self.osc8_spans(row, link, rows);
            return if is_web_url(uri) {
                Some(ScreenLink::Url {
                    url: uri.clone(),
                    spans,
                })
            } else if uri.len() <= MAX_LINK_BYTES && is_file_uri(uri) {
                let path = local_file_uri_path(uri.split('#').next()?)?;
                Some(ScreenLink::Paths(PathCandidates {
                    joined: None,
                    fragments: vec![PathCandidate { path, spans }],
                }))
            } else {
                None
            };
        }
        let (line, logical_rows) = self.link_text_at(row, col);
        *rows = logical_rows.start().saturating_sub(1)..=*logical_rows.end();
        let fragments = if line.is_complete()
            && line.hit <= MAX_LINK_BYTES
            && line.text.len() - line.hit <= MAX_LINK_BYTES
        {
            path_matches_at(&line, None)
        } else {
            PathMatches::default()
        };
        if fragments.paths.is_empty()
            && let Some(bytes) = plain_web_url_at(&line)
        {
            return Some(ScreenLink::Url {
                url: line.text[bytes.clone()].into(),
                spans: line.spans(bytes),
            });
        }
        let joined = self.joined_lines_at(CellPosition { row, col }, &line, logical_rows, rows);
        if let Some((joined, content)) = &joined
            && joined.has_path_at_broken_end(&fragments, content)
        {
            return None;
        }
        let joined = joined.and_then(|(joined, _)| (joined.lines.len() > 1).then_some(joined));
        let fragments: Vec<_> = fragments
            .paths
            .into_iter()
            .map(|matched| line.candidate(matched))
            .collect();
        (joined.is_some() || !fragments.is_empty())
            .then_some(ScreenLink::Paths(PathCandidates { joined, fragments }))
    }

    fn osc8_spans(
        &self,
        row: u16,
        link: &Hyperlink,
        rows: &mut RangeInclusive<u16>,
    ) -> Vec<LinkSpan> {
        let mut spans = vec![LinkSpan {
            row,
            cols: link.start_col..link.end_col,
        }];
        let mut current = row;
        let mut start = link.start_col;
        while start == 0 && current > 0 {
            *rows = (current - 1)..=*rows.end();
            let previous = &self.rows[usize::from(current - 1)];
            if previous.wrap == LineWrap::None {
                break;
            }
            let end = previous.link_cells().len() as u16;
            let Some(previous_link) = self
                .osc8_link_at(current - 1, end.saturating_sub(1))
                .filter(|previous| previous.uri == link.uri)
            else {
                break;
            };
            current -= 1;
            start = previous_link.start_col;
            spans.push(LinkSpan {
                row: current,
                cols: start..previous_link.end_col.min(end),
            });
        }
        spans.reverse();
        let mut current = row;
        let mut end = link.end_col;
        while let Some(line) = self.rows.get(usize::from(current))
            && line.wrap != LineWrap::None
            && usize::from(end) >= line.link_cells().len()
        {
            current += 1;
            if usize::from(current) == self.rows.len() {
                break;
            }
            *rows = *rows.start()..=current;
            let Some(next) = self
                .osc8_link_at(current, 0)
                .filter(|next| next.uri == link.uri)
            else {
                break;
            };
            end = next.end_col;
            spans.push(LinkSpan {
                row: current,
                cols: next.start_col..end,
            });
        }
        spans
    }

    fn joined_lines_at(
        &self,
        hit: CellPosition,
        line: &LinkText,
        logical_rows: RangeInclusive<u16>,
        rows: &mut RangeInclusive<u16>,
    ) -> Option<(JoinedLines, Range<usize>)> {
        if !line.is_complete() {
            return None;
        }
        let (Some(leading), Some(trailing)) =
            (self.edge_word(line, true), self.edge_word(line, false))
        else {
            return None;
        };
        let single_word = leading == trailing;
        let content = JoinedLine::content(line, &leading, &trailing);
        if !content.contains(&line.hit) {
            return None;
        }

        let neighbor_limit = MAX_JOINED_PATH_LINES - 1;
        let (mut before, broken_before) = match self.joinable_word(line, leading) {
            Some(word) => {
                self.joined_neighbors(*logical_rows.start(), neighbor_limit, word, true, rows)
            }
            None => (Vec::new(), false),
        };
        let remaining = if single_word {
            neighbor_limit - before.len()
        } else {
            neighbor_limit
        };
        let (after, broken_after) = match self.joinable_word(line, trailing) {
            Some(word) => self.joined_neighbors(*logical_rows.end(), remaining, word, false, rows),
            None => (Vec::new(), false),
        };
        if before.is_empty() && after.is_empty() && !broken_before && !broken_after {
            return None;
        }

        let hit_line = before.len();
        before.reverse();
        before.push(JoinedLine::new(line.clone(), content.clone()));
        before.extend(after);
        let hit = if before.iter().all(|line| {
            !line
                .text
                .contains([':', '"', '\'', '`', '(', ')', '[', ']', '{', '}', '<', '>'])
        }) && let Some(word) = span_at(&line.text, line.hit)
            && line.hit - word.start
                < line.text[word.clone()]
                    .trim_end_matches(TRAILING_PUNCTUATION)
                    .len()
            && let Ok(index) = line.cells.binary_search_by_key(&word.start, |&(at, _)| at)
        {
            let span = &line.cells[index].1;
            CellPosition {
                row: span.row,
                col: span.cols.start,
            }
        } else {
            hit
        };
        Some((
            JoinedLines {
                lines: before,
                hit_line,
                hit_line_is_single_word: single_word,
                hit,
                broken_before,
                broken_after,
            },
            content,
        ))
    }

    fn joined_neighbors(
        &self,
        mut boundary: u16,
        limit: usize,
        mut inner: EdgeWord,
        before: bool,
        rows: &mut RangeInclusive<u16>,
    ) -> (Vec<JoinedLine>, bool) {
        let mut bytes = inner.bytes;
        let mut lines = Vec::new();
        while let Some(row) = if before {
            boundary.checked_sub(1)
        } else {
            boundary.checked_add(1)
        } && usize::from(row) < self.rows.len()
        {
            let col = if before {
                self.rows[usize::from(row)]
                    .link_cells()
                    .len()
                    .saturating_sub(1) as u16
            } else {
                0
            };
            let (line, logical_rows) = self.link_text_at(row, col);
            let edge = self.edge_word(&line, !before);
            let first_checked = if before && edge.as_ref().is_none_or(|edge| edge.start == 0) {
                logical_rows.start().saturating_sub(1)
            } else {
                *logical_rows.start()
            };
            *rows = (*rows.start()).min(first_checked)..=(*rows.end()).max(*logical_rows.end());

            let Some(edge) = edge else {
                return (lines, !line.is_complete());
            };
            let width_is_unknown =
                !before && !line.ends_at_line_boundary && edge.end == line.cells.len();
            let Some(word) = self.joinable_word(&line, edge.clone()) else {
                break;
            };
            let fits = if before {
                word.free_tail_cols(self.cols, row) >= inner.width
            } else {
                inner.free_tail_cols(self.cols, boundary) >= word.width
            };
            if fits && !width_is_unknown {
                break;
            }
            if !line.is_complete() {
                return (lines, true);
            }
            bytes += word.bytes;
            if bytes > MAX_LINK_BYTES {
                break;
            }
            let Some(other_edge) = self.edge_word(&line, before) else {
                break;
            };
            if lines.len() == limit {
                return (lines, true);
            }
            let single_word = edge == other_edge;
            let (leading, trailing) = if before {
                (&other_edge, &edge)
            } else {
                (&edge, &other_edge)
            };
            let content = JoinedLine::content(&line, leading, trailing);
            lines.push(JoinedLine::new(line, content));
            if !single_word {
                break;
            }
            boundary = if before {
                *logical_rows.start()
            } else {
                *logical_rows.end()
            };
            inner = word;
        }
        (lines, false)
    }

    fn edge_word(&self, line: &LinkText, first: bool) -> Option<Range<usize>> {
        let cells = &line.cells;
        let blank = |(_, span): &(usize, LinkSpan)| {
            let cell = &self.rows[usize::from(span.row)].cells[usize::from(span.cols.start)];
            cell.style.flags & style_flags::HIDDEN == 0 && cell.ch.is_whitespace()
        };
        let (start, end) = if first {
            let start = cells.iter().position(|cell| !blank(cell))?;
            let end = start
                + cells[start..]
                    .iter()
                    .take_while(|cell| !blank(cell))
                    .count();
            (start, end)
        } else {
            let end = cells.iter().rposition(|cell| !blank(cell))? + 1;
            let width = cells[..end]
                .iter()
                .rev()
                .take_while(|cell| !blank(cell))
                .count();
            (end - width, end)
        };
        Some(start..end)
    }

    fn joinable_word(&self, line: &LinkText, edge: Range<usize>) -> Option<EdgeWord> {
        let cells = &line.cells[edge.clone()];
        let (start, _) = cells.first()?;
        let (_, last) = cells.last()?;
        let end = line.byte_at_cell(edge.end);
        if end - start > MAX_LINK_BYTES {
            return None;
        }
        for row in cells.chunk_by(|(_, a), (_, b)| a.row == b.row) {
            let first = &row[0].1;
            let last = &row.last()?.1;
            let line = &self.rows[usize::from(first.row)];
            let cols = first.cols.start..last.cols.end;
            if line.cells[usize::from(cols.start)..usize::from(cols.end).min(line.cells.len())]
                .iter()
                .any(|cell| cell.style.flags & style_flags::HIDDEN != 0)
                || line
                    .links
                    .iter()
                    .any(|link| link.start_col < cols.end && link.end_col > cols.start)
            {
                return None;
            }
        }
        Some(EdgeWord {
            last_row: last.row,
            width: cells
                .iter()
                .map(|(_, span)| usize::from(span.cols.end - span.cols.start))
                .sum(),
            last_col: last.cols.end,
            bytes: end - start,
        })
    }

    fn link_text_at(&self, hit_row: u16, hit_col: u16) -> (LinkText, RangeInclusive<u16>) {
        let hit_row = usize::from(hit_row);
        let hit_col = usize::from(hit_col);
        let mut start = hit_row;
        let mut preceding_cols = hit_col;
        while preceding_cols <= MAX_LINK_BYTES
            && start > 0
            && self.rows[start - 1].wrap != LineWrap::None
        {
            start -= 1;
            preceding_cols += self.rows[start].link_cells().len();
        }
        let mut text = String::new();
        let mut cells = Vec::new();
        let mut hit = 0;
        let mut relative_start = None;
        let mut hidden = Vec::new();
        let mut ends_at_line_boundary = false;
        let first_line = self.history_size.saturating_sub(self.display_offset);
        let mut last_row = hit_row;
        'rows: for (row, line) in self.rows.iter().enumerate().skip(start) {
            last_row = row;
            if first_line.saturating_add(row as u32) >= self.cwd_change_line {
                relative_start.get_or_insert(text.len());
            }
            for (col, cell) in line.link_cells().iter().enumerate() {
                if (row, col) > (hit_row, hit_col) && text.len() - hit > MAX_LINK_BYTES {
                    break 'rows;
                }
                if (row, col) == (hit_row, hit_col) {
                    hit = text.len();
                }
                if cell.style.flags & style_flags::WIDE_SPACER != 0 {
                    continue;
                }
                cells.push((text.len(), link_cell_span(row as u16, col as u16, cell)));
                if cell.style.flags & style_flags::HIDDEN != 0 {
                    hidden.push(text.len());
                    text.push(' ');
                    continue;
                }
                line.append_cell_text(col as u16, &mut text);
            }
            if line.wrap == LineWrap::None {
                ends_at_line_boundary = true;
                break;
            }
        }
        let line = LinkText {
            relative_start: relative_start.unwrap_or(text.len() + 1),
            text,
            cells,
            hit,
            starts_at_line_boundary: if start == 0 {
                !self.first_row_continues
            } else {
                self.rows[start - 1].wrap == LineWrap::None
            },
            ends_at_line_boundary,
            hidden,
        };
        (line, start as u16..=last_row as u16)
    }
}

impl EdgeWord {
    fn free_tail_cols(&self, cols: u16, last_row: u16) -> usize {
        usize::from(if self.last_row == last_row {
            cols.saturating_sub(self.last_col)
        } else {
            cols
        })
    }
}

impl JoinedLine {
    fn content(line: &LinkText, leading: &Range<usize>, trailing: &Range<usize>) -> Range<usize> {
        line.byte_at_cell(leading.start)..line.byte_at_cell(trailing.end)
    }

    fn new(mut line: LinkText, content: Range<usize>) -> Self {
        let first = line.cells.partition_point(|(at, _)| *at < content.start);
        let end = line.cells.partition_point(|(at, _)| *at < content.end);
        line.cells.truncate(end);
        line.cells.drain(..first);
        for (at, _) in &mut line.cells {
            *at -= content.start;
        }
        line.hidden.retain(|at| content.contains(at));
        for at in &mut line.hidden {
            *at -= content.start;
        }
        line.text.truncate(content.end);
        line.text.drain(..content.start);
        Self {
            text: line.text,
            cells: line.cells,
            relative_start: (line.relative_start < content.end)
                .then(|| line.relative_start.saturating_sub(content.start)),
            hidden: line.hidden,
        }
    }
}

impl JoinedLines {
    fn variants(&self, line_count: usize) -> impl Iterator<Item = Vec<PathCandidate>> + '_ {
        self.windows(line_count).flat_map(move |window| {
            (0..1 << (line_count - 1)).map(move |spaces| {
                let (line, required) = self.joined_text(window.clone(), spaces);
                path_matches_at(&line, Some(&required))
                    .paths
                    .into_iter()
                    .filter(|matched| {
                        matched.bytes.start <= required.start && matched.bytes.end >= required.end
                    })
                    .map(|matched| line.candidate(matched))
                    .collect()
            })
        })
    }

    fn windows(&self, line_count: usize) -> impl Iterator<Item = Range<usize>> + '_ {
        (0..=self.lines.len() - line_count)
            .rev()
            .map(move |start| start..start + line_count)
            .filter(|window| {
                window.contains(&self.hit_line)
                    && (window.start == self.hit_line
                        || window.end - 1 == self.hit_line
                        || self.hit_line_is_single_word)
            })
    }

    fn has_path_at_broken_end(&self, fragments: &PathMatches, content: &Range<usize>) -> bool {
        if !self.broken_before && !self.broken_after {
            return false;
        }
        let broken_ends = |window: Range<usize>| {
            (
                self.broken_before && window.start == 0,
                self.broken_after && window.end == self.lines.len(),
            )
        };
        let (before, after) = broken_ends(self.hit_line..self.hit_line + 1);
        fragments.reaches_end(content, before, after)
            || (2..=self.lines.len().min(MAX_JOINED_PATH_LINES))
                .rev()
                .any(|line_count| {
                    self.windows(line_count).any(|window| {
                        let (before, after) = broken_ends(window.clone());
                        (before || after)
                            && (0..1 << (line_count - 1)).any(|spaces| {
                                let (line, required) = self.joined_text(window.clone(), spaces);
                                path_matches_at(&line, Some(&required)).reaches_end(
                                    &(0..line.text.len()),
                                    before,
                                    after,
                                )
                            })
                    })
                })
    }

    fn joined_text(&self, window: Range<usize>, spaces: usize) -> (LinkText, Range<usize>) {
        let lines = &self.lines[window];
        let mut line = LinkText {
            text: String::new(),
            cells: Vec::new(),
            hit: 0,
            relative_start: usize::MAX,
            starts_at_line_boundary: true,
            ends_at_line_boundary: true,
            hidden: Vec::new(),
        };
        let mut first_end = 0;
        let mut last_start = 0;
        for (index, piece) in lines.iter().enumerate() {
            if index > 0 && spaces & (1 << (index - 1)) != 0 {
                line.text.push(' ');
            }
            last_start = line.text.len();
            for (at, span) in &piece.cells {
                let at = last_start + at;
                if span.row == self.hit.row && span.cols.contains(&self.hit.col) {
                    line.hit = at;
                }
                line.cells.push((at, span.clone()));
            }
            line.text.push_str(&piece.text);
            if let Some(relative_start) = piece.relative_start {
                line.relative_start = line.relative_start.min(last_start + relative_start);
            }
            line.hidden
                .extend(piece.hidden.iter().map(|at| last_start + at));
            if index == 0 {
                first_end = line.text.len();
            }
        }
        (line, first_end - 1..last_start + 1)
    }
}

fn link_cell_span(row: u16, col: u16, cell: &ScreenCell) -> LinkSpan {
    LinkSpan {
        row,
        cols: col..col
            + if cell.style.flags & style_flags::WIDE != 0 {
                2
            } else {
                1
            },
    }
}

fn path_matches_at(line: &LinkText, join: Option<&Range<usize>>) -> PathMatches {
    let spans_join = |bytes: &Range<usize>| {
        join.is_none_or(|required| bytes.start <= required.start && bytes.end >= required.end)
    };
    let quotes = match quoted_spans_at(&line.text, line.hit, QuoteSearch::Path) {
        Ok(quotes) => quotes,
        Err(QuoteError::Unpaired(at)) => {
            let unfinished_word =
                span_at(&line.text, line.hit).filter(|word| word.contains(&at) && spans_join(word));
            return PathMatches {
                paths: Vec::new(),
                unfinished_word,
            };
        }
        Err(QuoteError::Escaped) => return PathMatches::default(),
    };
    let mut paths = match quotes.at_hit {
        Some(quoted) => quoted_path_at(line, quoted).into_iter().collect(),
        None => unquoted_paths_at(line, &quotes, join),
    };
    paths.retain(|path| spans_join(&path.source));
    PathMatches {
        paths,
        unfinished_word: None,
    }
}

fn span_at(text: &str, hit: usize) -> Option<Range<usize>> {
    let before = text[..hit].rsplit(char::is_whitespace).next()?;
    let after = text[hit..].split(char::is_whitespace).next()?;
    (!after.is_empty()).then_some(hit - before.len()..hit + after.len())
}

fn quoted_path_at(line: &LinkText, quoted: Range<usize>) -> Option<PathMatch> {
    let start = quoted.start + 1;
    let end = quoted.end - 1;
    if !(start..end).contains(&line.hit)
        || end - start > MAX_LINK_BYTES
        || line.hidden_before_hit().is_some_and(|at| at >= start)
        || line.hidden_after_hit().is_some_and(|at| at < end)
    {
        return None;
    }
    let text = &line.text[start..end];
    let prefix = line.text[..quoted.start]
        .rsplit(char::is_whitespace)
        .next()?;
    let suffix = line.text[quoted.end..].split(char::is_whitespace).next()?;
    if prefix.contains("://") || suffix.contains("://") {
        return None;
    }
    let is_uri = text.contains("://");
    let token = quoted.start - prefix.len()..quoted.end + suffix.len();
    let bracket_limit = if is_uri {
        usize::MAX
    } else {
        MAX_PATH_BRACKET_LAYERS
    };
    let (body, _) = path_token_body(&line.text[token.clone()], bracket_limit, |_, _| {});
    let has_only_path_and_delimiters = body == &line.text[quoted.clone()];
    let path = if is_uri {
        if !has_only_path_and_delimiters {
            return None;
        }
        local_file_uri_path(text.split('#').next()?)?
    } else {
        literal_path(text)?
    };
    filter_stale_relative_path(line, start, path).map(|path| PathMatch {
        path,
        bytes: start..end,
        source: if has_only_path_and_delimiters {
            token
        } else {
            quoted
        },
    })
}

fn unquoted_paths_at(
    line: &LinkText,
    quotes: &QuotedSpans,
    join: Option<&Range<usize>>,
) -> Vec<PathMatch> {
    let visible_start = line.hidden_before_hit().map_or(0, |hidden| hidden + 1);
    let visible_end = line.hidden_after_hit().unwrap_or(line.text.len());
    let text = &line.text[visible_start..visible_end];
    let hit = line.hit - visible_start;
    let token = span_at(text, hit);
    let (start, end, limit) = if let Some(token) = &token {
        (token.start, token.end, MAX_PATH_NEIGHBORS + 1)
    } else if let (Some(start), Some(end)) =
        (token_start_before(text, hit), token_end_after(text, hit))
    {
        (start, end, MAX_PATH_NEIGHBORS)
    } else {
        return Vec::new();
    };

    let starts = std::iter::successors(Some(start), |&at| token_start_before(text, at)).take_while(
        |&start| {
            (start != 0 || line.hidden_before_hit().is_none())
                && visible_start + start >= quotes.previous_end
        },
    );
    let ends =
        std::iter::successors(Some(end), |&at| token_end_after(text, at)).take_while(|&end| {
            (end != text.len() || line.hidden_after_hit().is_none())
                && quotes.next_start.is_none_or(|at| visible_start + end <= at)
        });
    let mut paths = Vec::new();
    for start in starts.take(limit) {
        for end in ends.clone().take(limit) {
            let span = start..end;
            let single_token = token.as_ref() == Some(&span);
            if (span.len() > MAX_LINK_BYTES && (join.is_some() || !single_token))
                || (!single_token && text[start..end].contains("://"))
            {
                break;
            }
            if join.is_none_or(|required| {
                visible_start + start <= required.start && visible_start + end >= required.end
            }) {
                append_unquoted_paths(line, visible_start + start..visible_start + end, &mut paths);
            }
        }
    }
    paths
}

fn token_start_before(text: &str, at: usize) -> Option<usize> {
    let prefix = text[..at].trim_end();
    let token = prefix.rsplit(char::is_whitespace).next()?;
    (!token.is_empty()).then_some(prefix.len() - token.len())
}

fn token_end_after(text: &str, at: usize) -> Option<usize> {
    let suffix = text[at..].trim_start();
    let token = suffix.split(char::is_whitespace).next()?;
    (!token.is_empty()).then_some(text.len() - suffix.len() + token.len())
}

fn append_unquoted_paths(line: &LinkText, span: Range<usize>, paths: &mut Vec<PathMatch>) {
    let token = &line.text[span.clone()];
    let is_uri = token.contains("://");
    if !is_uri && token.contains('\0') {
        return;
    }
    let first_candidate = paths.len();
    let mut preserve = |name: &str, opening, reference_opening| {
        let start = span.start + opening;
        if is_uri
            || !(start..start + name.len()).contains(&line.hit)
            || name.len() >= libc::PATH_MAX as usize
            || name.split('/').any(path_component_is_overlong)
        {
            return;
        }
        if let Some(path) =
            filter_stale_relative_path(line, span.start + reference_opening, name.into())
        {
            let bytes = start..start + name.len();
            paths.push(PathMatch {
                path,
                source: span.clone(),
                bytes,
            });
        }
    };
    let bracket_limit = if is_uri {
        usize::MAX
    } else {
        MAX_PATH_BRACKET_LAYERS
    };
    let (body, opening) = path_token_body(token, bracket_limit, |name, at| preserve(name, at, at));
    let start = span.start + opening;
    if is_uri && (!(start..start + body.len()).contains(&line.hit) || body.len() > MAX_LINK_BYTES) {
        return;
    }
    let name = strip_line_and_column(path_reference(body, is_uri), |text| {
        preserve(text, opening, opening);
    });
    let (name, name_opening) = if opening < bracket_limit
        && let Some(inner) = strip_brackets(name)
    {
        preserve(name, opening, opening);
        let inner_opening = opening + 1;
        let (cleaned, nested) =
            path_token_body(inner, bracket_limit - inner_opening, |text, at| {
                preserve(text, inner_opening + at, opening);
            });
        (cleaned, inner_opening + nested)
    } else {
        (name, opening)
    };
    if is_uri {
        if let Some(path) = local_file_uri_path(name) {
            let bytes = start..start + body.len();
            paths.push(PathMatch {
                path,
                source: span,
                bytes,
            });
        }
    } else {
        preserve(name, name_opening, opening);
        paths[first_candidate..].reverse();
    }
}

fn path_component_is_overlong(component: &str) -> bool {
    if component.len() <= MAX_PATH_COMPONENT_LEN {
        return false;
    }
    if cfg!(target_os = "macos") {
        component
            .bytes()
            .filter(u8::is_ascii)
            .nth(MAX_PATH_COMPONENT_LEN)
            .is_some()
    } else {
        true
    }
}

fn path_reference(body: &str, is_uri: bool) -> &str {
    if is_uri && let Some((path, _)) = body.split_once(['#', '?']) {
        return path;
    }
    body
}

fn filter_stale_relative_path(line: &LinkText, start: usize, path: PathBuf) -> Option<PathBuf> {
    (start >= line.relative_start || path.is_absolute() || path.starts_with("~")).then_some(path)
}

fn plain_web_url_at(line: &LinkText) -> Option<Range<usize>> {
    let mut token = span_at(&line.text, line.hit)?;
    if (token.start == 0 && !line.starts_at_line_boundary)
        || line
            .hidden_before_hit()
            .is_some_and(|hidden| hidden + 1 == token.start)
    {
        return None;
    }
    if let Some(quoted) = quoted_spans_at(&line.text, token.start, QuoteSearch::BeforeUrl)
        .ok()?
        .at_hit
    {
        let body = &line.text[quoted.clone()];
        let open_len = body.chars().next()?.len_utf8();
        let (close, _) = body.char_indices().next_back()?;
        if is_file_uri(&body[open_len..close]) {
            return None;
        }
        token.end = token.end.min(quoted.start + close);
    }
    let word = &line.text[token.clone()];
    let (prefix, _) = word.split_once("://")?;
    let start = prefix
        .char_indices()
        .rev()
        .find_map(|(at, ch)| closing_delimiter(ch).map(|_| at + ch.len_utf8()))
        .unwrap_or(0);
    let scheme = &prefix[start..];
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }

    let before = &word[..start];
    let openings = &before[before
        .trim_end_matches(|ch| closing_delimiter(ch).is_some())
        .len()..];
    let candidate = &word[start..];
    let url = if let Some(open) = openings.chars().next_back() {
        let close = matching_delimiter(candidate, open, closing_delimiter(open)?)?;
        let mut suffix = &candidate[close..];
        for open in openings.chars().rev() {
            suffix = suffix.strip_prefix(closing_delimiter(open)?)?;
        }
        &candidate[..close]
    } else {
        if (token.end == line.text.len() && !line.ends_at_line_boundary)
            || line.hidden_after_hit() == Some(token.end)
        {
            return None;
        }
        trim_web_url_punctuation(candidate)
    };
    let authority = url
        .get(scheme.len() + "://".len()..)?
        .split(['/', '?', '#'])
        .next()?;
    (!authority.is_empty()
        && !authority.contains('\'')
        && url.len() <= MAX_LINK_BYTES
        && (token.start + start..token.start + start + url.len()).contains(&line.hit)
        && !url.contains(|ch: char| {
            ch.is_control() || matches!(ch, '\\' | '<' | '>' | '"' | '`' | '“' | '”' | '‘' | '’')
        }))
    .then_some(token.start + start..token.start + start + url.len())
}

fn closing_delimiter(open: char) -> Option<char> {
    Some(match open {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '<' => '>',
        '“' => '”',
        '‘' => '’',
        '"' | '\'' | '`' => open,
        _ => return None,
    })
}

fn matching_delimiter(text: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 0;
    let mut before = None;
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        let previous = before.replace(ch);
        if ch == close && !is_apostrophe(ch, previous, chars.peek().map(|&(_, ch)| ch)) {
            if depth == 0 {
                return Some(index);
            }
            depth -= 1;
        } else if ch == open && open != close {
            depth += 1;
        }
    }
    None
}

fn trim_web_url_punctuation(url: &str) -> &str {
    let mut depth = [0; 3];
    let mut end = 0;
    for (index, ch) in url.char_indices() {
        let closing = match ch {
            '(' => {
                depth[0] += 1;
                None
            }
            '[' => {
                depth[1] += 1;
                None
            }
            '{' => {
                depth[2] += 1;
                None
            }
            ')' => Some(&mut depth[0]),
            ']' => Some(&mut depth[1]),
            '}' => Some(&mut depth[2]),
            '.' | ',' | ';' | ':' | '!' | '?' => continue,
            _ => None,
        };
        if let Some(depth) = closing {
            if *depth == 0 {
                continue;
            }
            *depth -= 1;
        }
        end = index + ch.len_utf8();
    }
    &url[..end]
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuoteSearch {
    Path,
    BeforeUrl,
}

fn is_apostrophe(ch: char, before: Option<char>, after: Option<char>) -> bool {
    matches!(ch, '\'' | '’')
        && before.is_some_and(char::is_alphabetic)
        && after.is_some_and(char::is_alphabetic)
}

#[derive(Default)]
struct QuotedSpans {
    previous_end: usize,
    at_hit: Option<Range<usize>>,
    next_start: Option<usize>,
}

enum QuoteError {
    Escaped,
    Unpaired(usize),
}

fn quoted_spans_at(text: &str, hit: usize, search: QuoteSearch) -> Result<QuotedSpans, QuoteError> {
    let mut open = None;
    let mut spans = QuotedSpans::default();
    let mut previous = None;
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if search == QuoteSearch::BeforeUrl && index >= hit && open.is_none() {
            break;
        }
        let before = previous.replace(ch);
        let straight_quote = matches!(ch, '"' | '\'' | '`');
        let curly_quote = matches!(ch, '“' | '”' | '‘' | '’');
        if !(straight_quote || search == QuoteSearch::BeforeUrl && curly_quote)
            || is_apostrophe(ch, before, chars.peek().map(|&(_, ch)| ch))
        {
            continue;
        }
        if before == Some('\\') {
            return Err(QuoteError::Escaped);
        }
        match open {
            Some((start, quote)) if quote == ch => {
                let end = index + ch.len_utf8();
                if hit > index {
                    spans.previous_end = end;
                } else if hit < start {
                    spans.next_start.get_or_insert(start);
                } else {
                    spans.at_hit = Some(start..end);
                }
                open = None;
            }
            None => open = closing_delimiter(ch).map(|close| (index, close)),
            _ => {}
        }
    }
    match open {
        Some((at, _)) => Err(QuoteError::Unpaired(at)),
        None => Ok(spans),
    }
}

fn literal_path(text: &str) -> Option<PathBuf> {
    (!text.is_empty() && !text.contains('\0')).then(|| PathBuf::from(text))
}

pub fn resolve_file_path(path: &Path, cwd: Option<&Path>, home: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        Some(path.to_owned())
    } else if let Ok(relative) = path.strip_prefix("~") {
        Some(home.join(relative))
    } else {
        Some(cwd?.join(path))
    }
}

fn select_unique_path<T>(
    candidates: impl IntoIterator<Item = PathCandidate>,
    mut lookup: impl FnMut(&Path) -> io::Result<T>,
) -> Result<Option<(PathCandidate, T)>, ()> {
    let mut existing: Option<(PathCandidate, T)> = None;
    for candidate in candidates {
        if existing
            .as_ref()
            .is_some_and(|(found, _)| found.path.as_os_str() == candidate.path.as_os_str())
        {
            continue;
        }
        match lookup(&candidate.path) {
            Ok(value) => match &existing {
                None => existing = Some((candidate, value)),
                Some((found, _)) if found.path == candidate.path => {}
                Some(_) => return Err(()),
            },
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) || error.raw_os_error() == Some(libc::ENAMETOOLONG) => {}
            Err(_) => return Err(()),
        }
    }
    Ok(existing)
}

fn strip_line_and_column<'a>(mut path: &'a str, mut preserve: impl FnMut(&'a str)) -> &'a str {
    for _ in 0..2 {
        let Some((prefix, number)) = path.rsplit_once(':') else {
            break;
        };
        if number.is_empty()
            || !number.bytes().all(|byte| byte.is_ascii_digit())
            || prefix.is_empty()
            || prefix.ends_with('/')
        {
            break;
        }
        preserve(path);
        path = prefix;
    }
    path
}

fn path_token_body<'a>(
    text: &'a str,
    bracket_limit: usize,
    mut preserve: impl FnMut(&'a str, usize),
) -> (&'a str, usize) {
    let mut token = text;
    let mut opening = 0;
    let mut bracket_ends = None;
    loop {
        let body = trim_path_punctuation(token);
        for end in (body.len() + 1..=token.len()).rev() {
            preserve(&token[..end], opening);
        }
        if opening == bracket_limit {
            return (body, opening);
        }
        let Some((open, close)) = path_bracket_pair(body) else {
            return (body, opening);
        };
        if bracket_limit > MAX_PATH_BRACKET_LAYERS
            && bracket_ends.is_none()
            && PATH_OPEN_BRACKETS.contains(&body.as_bytes()[1])
        {
            bracket_ends = Some(matching_path_bracket_ends(text));
        }
        let wraps_body = if let Some(ends) = &bracket_ends {
            ends[opening] == opening + body.len()
        } else {
            matching_delimiter(&body[1..], open, close) == Some(body.len() - 2)
        };
        if !wraps_body {
            return (body, opening);
        }
        preserve(body, opening);
        token = &body[1..body.len() - 1];
        opening += 1;
    }
}

fn strip_brackets(text: &str) -> Option<&str> {
    let (open, close) = path_bracket_pair(text)?;
    (matching_delimiter(&text[1..], open, close) == Some(text.len() - 2))
        .then(|| &text[1..text.len() - 1])
}

fn path_bracket_pair(text: &str) -> Option<(char, char)> {
    let open = *text.as_bytes().first()?;
    let kind = PATH_OPEN_BRACKETS.iter().position(|&byte| byte == open)?;
    let close = PATH_CLOSE_BRACKETS[kind];
    text.ends_with(char::from(close))
        .then_some((char::from(open), char::from(close)))
}

fn matching_path_bracket_ends(text: &str) -> Vec<usize> {
    let mut ends = vec![0; text.len()];
    let mut openings = [0usize; PATH_OPEN_BRACKETS.len()];
    for (index, byte) in text.bytes().enumerate() {
        if let Some(kind) = PATH_OPEN_BRACKETS.iter().position(|&open| open == byte) {
            ends[index] = openings[kind];
            openings[kind] = index + 1;
        } else if let Some(kind) = PATH_CLOSE_BRACKETS.iter().position(|&close| close == byte)
            && let Some(opening) = openings[kind].checked_sub(1)
        {
            openings[kind] = ends[opening];
            ends[opening] = index + 1;
        }
    }
    ends
}

fn trim_path_punctuation(path: &str) -> &str {
    let trimmed = path.trim_end_matches(TRAILING_PUNCTUATION);
    if trimmed.is_empty() || trimmed.ends_with('/') {
        let without_non_dot_punctuation = path.trim_end_matches([',', ';', ':']);
        if without_non_dot_punctuation.is_empty() || without_non_dot_punctuation.ends_with('/') {
            return path;
        }
        return without_non_dot_punctuation;
    }
    trimmed
}

fn is_web_url(uri: &str) -> bool {
    uri.starts_with("https://") || uri.starts_with("http://")
}

#[cfg(test)]
mod tests {
    use super::*;
    use fief_core::protocol::{Cell, FrameLine, SessionId};

    #[derive(Debug, PartialEq, Eq)]
    enum TestLink {
        Url(String),
        Paths(Vec<PathBuf>),
    }

    fn link_at(screen: &Screen, row: u16, col: u16) -> Option<TestLink> {
        match screen.link_at(row, col).target? {
            ScreenLink::Url { url, .. } => Some(TestLink::Url(url)),
            ScreenLink::Paths(paths) => (!paths.fragments.is_empty()).then(|| {
                TestLink::Paths(
                    paths
                        .fragments
                        .into_iter()
                        .map(|candidate| candidate.path)
                        .collect(),
                )
            }),
        }
    }

    fn select_unique_existing_path<T>(
        paths: Vec<PathBuf>,
        lookup: impl FnMut(&Path) -> io::Result<T>,
    ) -> Option<(PathBuf, T)> {
        select_unique_path(
            paths.into_iter().map(|path| PathCandidate {
                path,
                spans: vec![],
            }),
            lookup,
        )
        .ok()
        .flatten()
        .map(|(candidate, value)| (candidate.path, value))
    }

    fn frame(rows: &[&str], full: bool) -> Frame {
        let cols = rows
            .iter()
            .map(|row| row.chars().count())
            .max()
            .unwrap_or(0) as u16;
        Frame {
            session: SessionId("s".into()),
            cols,
            rows: rows.len() as u16,
            display_offset: 0,
            history_size: 0,
            first_row_continues: false,
            cwd_change_line: 0,
            cwd: None,
            cursor: None,
            mode: TerminalMode::empty(),
            background: 0,
            foreground: 1,
            cursor_color: 1,
            selection: None,
            has_selection: false,
            full,
            more_parts: false,
            styles: vec![Style {
                fg: 1,
                bg: None,
                flags: 0,
                underline_color: None,
            }],
            lines: rows
                .iter()
                .enumerate()
                .map(|(index, text)| FrameLine {
                    row: index as u16,
                    wrap: LineWrap::None,
                    cells: text.chars().map(|ch| Cell { ch, style: 0 }).collect(),
                    zerowidth: vec![],
                    links: vec![],
                })
                .collect(),
        }
    }

    #[test]
    fn a_metadata_frame_keeps_rows_and_applies_modes_before_the_next_delta() {
        let initial = frame(&["first", "second"], true);
        let mut screen = Screen::default();
        assert!(screen.apply(initial.clone()).unwrap().visible);
        let first_revision = screen.rows[0].paint_revision();
        let second_revision = screen.rows[1].paint_revision();

        let mut delta = initial;
        delta.full = false;
        delta.lines.clear();
        delta.mode = TerminalMode::BRACKETED_PASTE;
        delta.history_size = 32;
        delta.cwd = Some("/work".into());
        let changes = screen.apply(delta.clone()).unwrap();
        assert!(!changes.visible);
        assert_eq!(screen.mode, TerminalMode::BRACKETED_PASTE);
        assert_eq!(screen.history_size, 32);
        assert_eq!(screen.cwd(), Some(Path::new("/work")));

        delta.lines = frame(&["first", "change"], false).lines;
        delta.lines.remove(0);
        assert!(screen.apply(delta).unwrap().visible);
        assert_eq!(screen.rows[0].paint_revision(), first_revision);
        assert_ne!(screen.rows[1].paint_revision(), second_revision);
        assert_eq!(text(&screen.rows[0]), "first");
        assert_eq!(text(&screen.rows[1]), "change");
    }

    #[test]
    fn invalid_delta_does_not_apply_a_valid_row_or_frame_metadata() {
        let initial = frame(&["first", "second"], true);
        let mut screen = Screen::default();
        screen.apply(initial).unwrap();
        let mut delta = frame(&["other", "update"], false);
        delta.lines[1].cells[0].style = 1;
        delta.history_size = 20;
        delta.mode = TerminalMode::BRACKETED_PASTE;
        assert!(screen.apply(delta).is_err());
        assert_eq!(text(&screen.rows[0]), "first");
        assert_eq!(text(&screen.rows[1]), "second");
        assert_eq!(screen.mode, TerminalMode::empty());
        assert_eq!(screen.history_size, 0);
    }

    #[test]
    fn color_changes_and_history_growth_keep_the_link_but_text_and_osc8_changes_invalidate_it() {
        let mut screen = Screen::default();
        let mut frame = frame(&["https://example.com"], true);
        screen.apply(frame.clone()).unwrap();
        let hit = screen.link_at(0, 2);
        assert!(hit.target.is_some());

        frame.full = false;
        frame.styles[0].fg = 8;
        frame.history_size += 1;
        let changes = screen.apply(frame.clone()).unwrap();
        assert!(changes.visible);
        assert!(!changes.links_changed(&hit.rows));
        assert_eq!(screen.link_at(0, 2).target, hit.target);

        frame.lines[0].cells[8].ch = 'X';
        assert!(
            screen
                .apply(frame.clone())
                .unwrap()
                .links_changed(&hit.rows)
        );
        assert_ne!(screen.link_at(0, 2).target, hit.target);

        frame.lines[0].links.push(Hyperlink {
            start_col: 0,
            end_col: 7,
            uri: "https://osc8.example".into(),
        });
        let changes = screen.apply(frame).unwrap();
        assert!(!changes.visible);
        assert!(changes.links_changed(&hit.rows));
        assert!(
            matches!(screen.link_at(0, 2).target, Some(ScreenLink::Url { url, .. }) if url == "https://osc8.example")
        );
    }

    #[test]
    fn repeated_missing_path_candidates_are_looked_up_once() {
        let fragment = |path: &str| PathCandidate {
            path: path.into(),
            spans: vec![],
        };
        let candidates = PathCandidates {
            joined: None,
            fragments: vec![
                fragment("missing"),
                fragment("missing"),
                fragment("present"),
            ],
        };
        let mut lookups = Vec::new();
        let (found, ()) = candidates
            .resolve(
                Some(Path::new("/work")),
                Path::new("/home"),
                |path| {
                    lookups.push(path.to_owned());
                    if path.ends_with("present") {
                        Ok(())
                    } else {
                        Err(io::ErrorKind::NotFound.into())
                    }
                },
                || true,
            )
            .unwrap();
        assert_eq!(found.path, Path::new("/work/present"));
        assert_eq!(
            lookups,
            [
                PathBuf::from("/work/missing"),
                PathBuf::from("/work/present")
            ]
        );
    }

    fn text(row: &Row) -> String {
        row.cells.iter().map(|cell| cell.ch).collect()
    }

    fn path(text: &str) -> TestLink {
        paths(&[text])
    }

    fn paths(texts: &[&str]) -> TestLink {
        TestLink::Paths(texts.iter().map(PathBuf::from).collect())
    }

    fn path_candidates(screen: &Screen, row: u16, col: u16) -> Vec<PathBuf> {
        match link_at(screen, row, col) {
            Some(TestLink::Paths(paths)) => paths,
            other => panic!("expected path candidates, got {other:?}"),
        }
    }

    fn assert_path_selection(line: &str, col: u16, first: &str, second: &str) {
        let mut screen = Screen::default();
        screen.apply(frame(&[line], true)).unwrap();
        let candidates = path_candidates(&screen, 0, col);
        for (present, expected) in [
            (&[first, second][..], None),
            (&[first][..], Some(first)),
            (&[second][..], Some(second)),
        ] {
            let selected = select_unique_existing_path(candidates.clone(), |path| {
                if present.iter().any(|name| path == Path::new(name)) {
                    Ok(())
                } else {
                    Err(io::ErrorKind::NotFound.into())
                }
            });
            assert_eq!(
                selected.map(|(path, ())| path),
                expected.map(PathBuf::from),
                "{line}, column {col}, present: {present:?}"
            );
        }
    }

    #[test]
    fn cleanup_preserves_printed_and_cleaned_path_candidates() {
        for (line, cleaned) in [
            ("src/main.rs:42:5", "src/main.rs"),
            ("(src/main.rs)", "src/main.rs"),
            ("file.txt.", "file.txt"),
            ("Report.pdf.", "Report.pdf"),
            ("My Report.pdf.", "My Report.pdf"),
            ("[My Report.pdf]", "My Report.pdf"),
            ("(My Report.pdf)", "My Report.pdf"),
            ("[[My Report.pdf]]", "[My Report.pdf]"),
            ("([My Report.pdf]).", "My Report.pdf"),
            ("([My Report.pdf]).", "([My Report.pdf])"),
            ("My Report.pdf:42", "My Report.pdf"),
            ("My Report.pdf:42:7", "My Report.pdf"),
            ("My Report.pdf:42:7", "My Report.pdf:42"),
        ] {
            assert_path_selection(line, 3, line, cleaned);
        }
    }

    #[test]
    fn cleanup_checks_click_containment_for_each_candidate() {
        assert_path_selection("[My Report.pdf]", 0, "[My Report.pdf]", "[My");
        for (line, col, expected) in [
            (
                "[[My Report.pdf]]",
                1,
                paths(&["[[My", "[My Report.pdf]", "[[My Report.pdf]]"]),
            ),
            ("file.txt.,", 8, paths(&["file.txt.", "file.txt.,"])),
            (
                "file.txt:42:5",
                10,
                paths(&["file.txt:42", "file.txt:42:5"]),
            ),
            ("file.txt:42:5", 12, path("file.txt:42:5")),
        ] {
            let mut screen = Screen::default();
            screen.apply(frame(&[line], true)).unwrap();
            assert_eq!(link_at(&screen, 0, col), Some(expected), "{line}");
        }
    }

    #[test]
    fn cleanup_preserves_each_trailing_punctuation_step() {
        assert_path_selection("My Report.pdf.,", 3, "My Report.pdf.", "My Report.pdf");
    }

    #[test]
    fn cleanup_limits_bracket_removal_to_two_layers() {
        let line = "((([My Report.pdf]):42))";
        let mut screen = Screen::default();
        screen.apply(frame(&[line], true)).unwrap();
        assert_eq!(
            link_at(&screen, 0, 6),
            Some(paths(&[
                "([My Report.pdf])",
                "([My Report.pdf]):42",
                "(([My Report.pdf]):42)",
                line
            ]))
        );
        assert_path_selection(line, 6, "([My Report.pdf])", "([My Report.pdf]):42");

        let line = format!("{}내 Report.pdf{}", "[".repeat(500), "]".repeat(500));
        screen.apply(frame(&[&line], true)).unwrap();
        assert!(link_at(&screen, 0, 501).is_none());
    }

    #[test]
    fn candidates_beyond_os_name_limits_are_skipped_before_lookup() {
        let prefix = "a".repeat(255);
        let line = format!("{prefix} README.md");
        let mut screen = Screen::default();
        screen.apply(frame(&[&line], true)).unwrap();
        let candidates = path_candidates(&screen, 0, (prefix.len() + 1) as u16);
        let selected = select_unique_existing_path(candidates, |path| {
            assert_eq!(path, Path::new("README.md"));
            Ok(())
        });
        assert_eq!(selected, Some(("README.md".into(), ())));

        screen.apply(frame(&[&prefix], true)).unwrap();
        assert_eq!(link_at(&screen, 0, 0), Some(path(&prefix)));

        let line = "d/".repeat(libc::PATH_MAX as usize / 2);
        screen.apply(frame(&[&line], true)).unwrap();
        assert!(link_at(&screen, 0, 1).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_path_components_can_exceed_255_utf8_bytes() {
        let name = "e\u{301}".repeat(130);
        let mut screen = Screen::default();
        screen.apply(frame(&[&name], true)).unwrap();
        assert_eq!(link_at(&screen, 0, 0), Some(path(&name)));
    }

    #[test]
    fn plain_file_uri_only_looks_up_the_cleaned_path() {
        let mut screen = Screen::default();
        screen
            .apply(frame(&["file:///tmp/Report.pdf."], true))
            .unwrap();
        let selected = select_unique_existing_path(path_candidates(&screen, 0, 13), |path| {
            assert_eq!(path, Path::new("/tmp/Report.pdf"));
            Ok(())
        });
        assert_eq!(selected, Some(("/tmp/Report.pdf".into(), ())));
    }

    #[test]
    fn unique_existing_path_treats_only_definite_absence_as_missing() {
        for (error, expected) in [
            (io::ErrorKind::NotFound, Some((PathBuf::from("found"), 42))),
            (
                io::ErrorKind::NotADirectory,
                Some((PathBuf::from("found"), 42)),
            ),
            (io::ErrorKind::PermissionDenied, None),
            (io::ErrorKind::Other, None),
        ] {
            for unavailable in ["a/file", "z/file"] {
                let selected =
                    select_unique_existing_path(vec!["found".into(), unavailable.into()], |path| {
                        if path == Path::new("found") {
                            Ok(42)
                        } else {
                            Err(error.into())
                        }
                    });
                assert_eq!(selected, expected, "{error:?} on {unavailable}");
            }
        }
    }

    #[test]
    fn unique_existing_path_deduplicates_and_requires_one_match() {
        let mut lookups = 0;
        let selected = select_unique_existing_path(vec!["found".into(); 2], |_| {
            lookups += 1;
            Ok(42)
        });
        assert_eq!(selected, Some(("found".into(), 42)));
        assert_eq!(lookups, 1);
        assert_eq!(
            select_unique_existing_path(vec!["found".into(), "other".into()], |_| Ok(42)),
            None
        );
        assert_eq!(
            select_unique_existing_path(vec!["missing".into()], |_| {
                Err::<(), _>(io::ErrorKind::NotFound.into())
            }),
            None
        );
    }

    #[test]
    fn concealed_path_fragments_require_visible_whitespace_at_the_boundary() {
        let mut screen = Screen::default();
        for (line, hidden, hit, expected) in [
            ("My Report.pdf.bak", 13..17, 2, None),
            ("old-My Report.pdf", 0..4, 6, None),
            ("My Report.pdf .bak", 14..18, 2, Some(path("My Report.pdf"))),
            ("old- My Report.pdf", 0..4, 7, Some(path("My Report.pdf"))),
            ("old-My Report.pdf", 0..4, 8, Some(path("Report.pdf"))),
            ("'My Secret Report.pdf'", 4..10, 11, None),
        ] {
            let mut snapshot = frame(&[line], true);
            snapshot.styles.push(Style {
                flags: style_flags::HIDDEN,
                ..snapshot.styles[0]
            });
            for cell in &mut snapshot.lines[0].cells[hidden] {
                cell.style = 1;
            }
            screen.apply(snapshot).unwrap();
            assert_eq!(link_at(&screen, 0, hit), expected, "{line}");
        }
    }

    #[test]
    fn unquoted_paths_stop_at_complete_quoted_spans() {
        let mut screen = Screen::default();
        for (line, hit, expected) in [
            ("'first file.pdf' notes.txt", 18, "notes.txt"),
            (r#"notes.txt "last file.pdf""#, 1, "notes.txt"),
            (
                "`first file.pdf` notes.txt 'last file.pdf'",
                18,
                "notes.txt",
            ),
            ("'first file.pdf' notes.txt", 8, "first file.pdf"),
        ] {
            screen.apply(frame(&[line], true)).unwrap();
            assert_eq!(link_at(&screen, 0, hit), Some(path(expected)), "{line}");
        }
        screen.apply(frame(&["James' Report.pdf"], true)).unwrap();
        assert_eq!(link_at(&screen, 0, 8), None);
    }

    #[test]
    fn column_listings_include_each_span_covering_the_click() {
        let mut screen = Screen::default();
        screen.apply(frame(&["a b.txt  c.txt"], true)).unwrap();
        for (col, expected) in [
            (
                2,
                &(["b.txt", "a b.txt", "b.txt  c.txt", "a b.txt  c.txt"])[..],
            ),
            (1, &["a b.txt", "a b.txt  c.txt"]),
            (8, &["b.txt  c.txt", "a b.txt  c.txt"]),
        ] {
            let mut actual = path_candidates(&screen, 0, col);
            actual.sort();
            let mut expected: Vec<_> = expected.iter().map(PathBuf::from).collect();
            expected.sort();
            assert_eq!(actual, expected, "column {col}");
        }
    }

    #[test]
    fn long_listings_include_the_filename_after_the_metadata() {
        let mut screen = Screen::default();
        let line = "-rw-r--r-- 1 me staff 10 Dec 2 My Report.pdf";
        screen.apply(frame(&[line], true)).unwrap();
        for word in ["My", "Report.pdf"] {
            let col = line.find(word).unwrap() as u16;
            assert!(path_candidates(&screen, 0, col).contains(&PathBuf::from("My Report.pdf")));
        }
    }

    #[test]
    fn absolute_paths_with_spaces_join_wraps_and_trim_delimiters_and_locations() {
        let rows = ["[/tmp/Application", " Support/Code]:42:7,", "next.rs"];
        let target = PathBuf::from("/tmp/Application Support/Code");
        let mut snapshot = frame(&rows, true);
        snapshot.lines[0].wrap = LineWrap::AtLastCell;
        let mut screen = Screen::default();
        screen.apply(snapshot.clone()).unwrap();
        for (row, col) in [(0, 5), (1, 0), (1, 5)] {
            let candidates = path_candidates(&screen, row, col);
            assert!(candidates.contains(&target));
            assert!(
                candidates
                    .iter()
                    .all(|path| !path.to_string_lossy().contains("next.rs"))
            );
        }

        snapshot.first_row_continues = true;
        screen.apply(snapshot).unwrap();
        assert_eq!(link_at(&screen, 1, 5), None);
        let mut clipped = frame(&rows[..2], true);
        for line in &mut clipped.lines {
            line.wrap = LineWrap::AtLastCell;
        }
        screen.apply(clipped).unwrap();
        assert_eq!(link_at(&screen, 0, 5), None);
    }

    #[test]
    fn unquoted_candidates_are_bounded_by_tokens_and_bytes() {
        let mut screen = Screen::default();
        let line = "outside a b c d e f hit g h i j k l outside";
        screen.apply(frame(&[line], true)).unwrap();
        let hit = line.find("hit").unwrap() as u16;
        let candidates = path_candidates(&screen, 0, hit);
        assert_eq!(candidates.len(), 49);
        assert!(candidates.contains(&PathBuf::from("a b c d e f hit g h i j k l")));
        assert!(
            candidates
                .iter()
                .all(|path| !path.to_str().unwrap().contains("outside"))
        );

        let left = "a".repeat(2300);
        let right = "é".repeat(1150);
        let line = format!("{left} hit {right}");
        screen.apply(frame(&[&line], true)).unwrap();
        assert_eq!(
            link_at(&screen, 0, (left.len() + 1) as u16),
            Some(path("hit"))
        );
    }

    #[test]
    fn concealed_cells_are_blanks_for_text_and_explicit_links() {
        let mut concealed = frame(&["./file X ./other", "https://site.dev/xTAIL"], true);
        concealed.styles.push(Style {
            flags: style_flags::HIDDEN,
            ..concealed.styles[0]
        });
        concealed.lines[0].cells[7].style = 1;
        concealed.lines[0].zerowidth.push((7, "\u{301}".into()));
        concealed.lines[0].links.push(Hyperlink {
            start_col: 7,
            end_col: 8,
            uri: "file:///tmp/hidden".into(),
        });
        for cell in &mut concealed.lines[1].cells[18..] {
            cell.style = 1;
        }
        let mut screen = Screen::default();
        screen.apply(concealed).unwrap();
        assert_eq!(link_at(&screen, 0, 3), Some(path("./file")));
        assert_eq!(link_at(&screen, 0, 7), None);
        assert_eq!(link_at(&screen, 0, 11), Some(path("./other")));
        assert_eq!(link_at(&screen, 1, 19), None);
        assert_eq!(link_at(&screen, 1, 10), None);
    }

    #[test]
    fn apostrophes_between_letters_preserve_paths_and_quote_pairing() {
        let mut screen = Screen::default();
        screen
            .apply(frame(&["don't 'my file.rs'", "src/don't.rs"], true))
            .unwrap();
        assert_eq!(link_at(&screen, 0, 11), Some(path("my file.rs")));
        assert_eq!(link_at(&screen, 1, 9), Some(path("src/don't.rs")));
    }

    #[test]
    fn unterminated_quotes_in_wrapped_output_block_inner_links() {
        let mut screen = Screen::default();
        let mut clipped = frame(&["ok.rs 'my file.rs https://site.dev more"], true);
        clipped.lines[0].wrap = LineWrap::AtLastCell;
        screen.apply(clipped).unwrap();
        assert_eq!(link_at(&screen, 0, 1), None);
        assert_eq!(link_at(&screen, 0, 12), None);
        assert_eq!(link_at(&screen, 0, 24), None);
        screen.apply(frame(&["'my file.rs"], true)).unwrap();
        assert_eq!(link_at(&screen, 0, 6), None);
        screen.apply(frame(&[r#""a\"b\"c""#], true)).unwrap();
        assert_eq!(link_at(&screen, 0, 1), None);
    }

    #[test]
    fn rejected_file_uris_do_not_yield_inner_paths() {
        let mut screen = Screen::default();
        for token in [
            "file://remote(/tmp/report.rs)",
            "Read(file://remote(/tmp/report.rs))",
            "'file://remote(/tmp/report.rs)'",
            "file://remote/tmp/'report.rs'",
            "file://remote/tmp/'my report.rs'",
            "file://remote/tmp/'file:///tmp/report.rs'",
            "Read(file://remote/tmp/'report.rs')",
            "path=file://remote/tmp/report.rs",
            "path='file:///tmp/report.rs'",
        ] {
            screen.apply(frame(&[token], true)).unwrap();
            assert_eq!(
                link_at(&screen, 0, (token.find("report").unwrap() + 1) as u16),
                None,
                "{token}"
            );
        }
    }

    #[test]
    fn only_current_directory_relative_paths_are_candidates_after_a_change() {
        let mut snapshot = frame(
            &[
                "before.rs /tmp/before.rs file:///tmp/report.md ~/home.rs",
                "src/cut",
                "off.rs after.rs",
            ],
            true,
        );
        snapshot.history_size = 20;
        snapshot.display_offset = 18;
        snapshot.cwd_change_line = 4;
        snapshot.cwd = Some("/new".into());
        snapshot.lines[1].wrap = LineWrap::AtLastCell;
        let mut screen = Screen::default();
        screen.apply(snapshot).unwrap();
        assert_eq!(screen.cwd(), Some(Path::new("/new")));
        assert_eq!(link_at(&screen, 0, 3), None);
        assert_eq!(link_at(&screen, 0, 15), Some(path("/tmp/before.rs")));
        assert_eq!(link_at(&screen, 0, 33), Some(path("/tmp/report.md")));
        assert_eq!(link_at(&screen, 0, 49), Some(path("~/home.rs")));
        assert_eq!(link_at(&screen, 1, 2), None);
        assert_eq!(link_at(&screen, 2, 2), None);
        assert_eq!(link_at(&screen, 2, 9), Some(path("after.rs")));

        let mut wrapped = frame(&["old-prefix (", "note.rs):42"], true);
        wrapped.lines[0].wrap = LineWrap::AtLastCell;
        wrapped.cwd_change_line = 1;
        wrapped.cwd = Some("/new".into());
        screen.apply(wrapped).unwrap();
        assert_eq!(link_at(&screen, 1, 2), None);
    }

    #[test]
    fn token_punctuation_is_optional_and_quoted_punctuation_is_literal() {
        let mut screen = Screen::default();
        screen
            .apply(frame(
                &["report.", "(report.)", "'report.'", "src/..,"],
                true,
            ))
            .unwrap();
        assert_eq!(link_at(&screen, 0, 3), Some(paths(&["report", "report."])));
        assert_eq!(link_at(&screen, 0, 6), Some(path("report.")));
        assert_eq!(
            link_at(&screen, 1, 3),
            Some(paths(&["report", "report.", "(report.)"]))
        );
        assert_eq!(link_at(&screen, 2, 3), Some(path("report.")));
        assert_eq!(link_at(&screen, 3, 3), Some(paths(&["src/..", "src/..,"])));
    }

    #[test]
    fn clipped_osc8_links_keep_their_targets_while_clipped_plain_urls_do_not_open() {
        let mut screen = Screen::default();
        let plain = "https://site.dev/partial";
        for (clipped_above, wrap) in [(true, LineWrap::None), (false, LineWrap::AtLastCell)] {
            let mut clipped = frame(&[plain], true);
            clipped.first_row_continues = clipped_above;
            clipped.lines[0].wrap = wrap;
            screen.apply(clipped.clone()).unwrap();
            assert_eq!(link_at(&screen, 0, 6), None);
            for (uri, expected) in [
                ("file:///tmp/full.txt", path("/tmp/full.txt")),
                (
                    "https://site.dev/full",
                    TestLink::Url("https://site.dev/full".into()),
                ),
            ] {
                clipped.lines[0].links = vec![Hyperlink {
                    start_col: 0,
                    end_col: plain.len() as u16,
                    uri: uri.into(),
                }];
                screen.apply(clipped.clone()).unwrap();
                assert_eq!(link_at(&screen, 0, 6), Some(expected));
            }
        }
    }

    #[test]
    fn partial_frames_replace_only_their_rows() {
        let mut screen = Screen::default();
        screen.apply(frame(&["abc", "def"], true)).unwrap();
        let mut update = frame(&["xyz"], false);
        update.rows = 2;
        update.cols = 3;
        screen.apply(update).unwrap();
        assert_eq!(
            screen.rows.iter().map(text).collect::<Vec<_>>(),
            ["xyz", "def"]
        );
    }

    #[test]
    fn non_file_schemes_never_produce_paths_from_plain_text() {
        let mut screen = Screen::default();
        for (token, web_url) in [
            ("https://example.com/a", Some((0, "https://example.com/a"))),
            ("ééhttps://example.com.", None),
            ("ssh://remote/README.md", None),
            ("[custom://name/path]", None),
        ] {
            screen.apply(frame(&[token], true)).unwrap();
            for col in 0..screen.cols {
                let expected = web_url.and_then(|(start, url)| {
                    (start..start + url.len())
                        .contains(&usize::from(col))
                        .then(|| TestLink::Url(url.into()))
                });
                assert_eq!(link_at(&screen, 0, col), expected, "{token}, column {col}");
            }
        }
    }

    #[test]
    fn plain_web_urls_open_from_every_url_cell_without_surrounding_punctuation() {
        let mut screen = Screen::default();
        for (before, url, after) in [
            ("see ", "https://example.com/a", "). ok"),
            ("<`", "http://localhost:3000", "`>,;:"),
            (
                "['\"",
                "https://github.com/org/repo/pull/new/branch?quick=1#files",
                "\"'],",
            ),
            ("(", "http://[::1]:3000/wiki/Example_(test)", ")."),
            ("<", "http://[::1]", ">."),
        ] {
            let line = format!("{before}{url}{after}");
            let mut snapshot = frame(&[&line], true);
            snapshot.cwd_change_line = 1;
            screen.apply(snapshot).unwrap();
            for col in 0..screen.cols {
                let expected = (before.len()..before.len() + url.len())
                    .contains(&usize::from(col))
                    .then(|| TestLink::Url(url.into()));
                assert_eq!(link_at(&screen, 0, col), expected, "{line}, column {col}");
            }
        }
    }

    #[test]
    fn web_urls_inside_other_schemes_are_not_links() {
        let mut screen = Screen::default();
        for token in [
            "custom+https://site.dev/path",
            "ssh://remote/https://site.dev/path",
            "https://",
            "'http://'.",
        ] {
            screen.apply(frame(&[token], true)).unwrap();
            for col in 0..screen.cols {
                assert_eq!(link_at(&screen, 0, col), None, "{token}, column {col}");
            }
        }
    }

    #[test]
    fn an_angle_bracket_ends_the_url_before_an_adjacent_host() {
        let mut screen = Screen::default();
        screen
            .apply(frame(&["<https://one.test>@two.test"], true))
            .unwrap();
        for col in 1..17 {
            assert_eq!(
                link_at(&screen, 0, col),
                Some(TestLink::Url("https://one.test".into()))
            );
        }
        assert_eq!(link_at(&screen, 0, 17), None);
        assert_eq!(link_at(&screen, 0, 23), None);

        for line in ["https://one.test>@two.test", r"https://one.test\@two.test"] {
            screen.apply(frame(&[line], true)).unwrap();
            assert_eq!(link_at(&screen, 0, 10), None, "{line}");
        }
    }

    #[test]
    fn a_quoted_file_uri_keeps_its_path_when_its_fragment_contains_a_web_url() {
        let mut screen = Screen::default();
        let line = r#""file:///tmp/report.txt#See https://example.test/guide""#;
        screen.apply(frame(&[line], true)).unwrap();
        for col in line.find("https://").unwrap()..line.len() - 1 {
            assert_eq!(
                link_at(&screen, 0, col as u16),
                Some(path("/tmp/report.txt"))
            );
        }
    }

    #[test]
    fn web_schemes_require_a_boundary_and_keep_their_printed_case() {
        let mut screen = Screen::default();
        for (line, expected) in [
            ("blob:https://example.test/id", None),
            ("xhttps://example.test/id", None),
            ("1https://example.test/id", None),
            ("HTTPS://example.test/id", Some("HTTPS://example.test/id")),
            ("see <HtTp://localhost:3000>", Some("HtTp://localhost:3000")),
        ] {
            screen.apply(frame(&[line], true)).unwrap();
            let col = line.find("://").unwrap() as u16 + 3;
            assert_eq!(
                link_at(&screen, 0, col),
                expected.map(|url| TestLink::Url(url.into())),
                "{line}"
            );
        }
    }

    #[test]
    fn a_complete_url_opens_when_later_text_wraps_past_the_viewport() {
        let mut screen = Screen::default();
        let url = "https://example.com/src/main.rs";
        for (before, after) in [(" ", " later 'clipped"), ("<", ">@later-text")] {
            let line = format!("{before}{url}{after}");
            let mut snapshot = frame(&[&line], true);
            snapshot.lines[0].wrap = LineWrap::AtLastCell;
            screen.apply(snapshot).unwrap();
            assert_eq!(link_at(&screen, 0, 0), None);
            for col in 1..=url.len() as u16 {
                assert_eq!(link_at(&screen, 0, col), Some(TestLink::Url(url.into())));
            }
            assert_eq!(link_at(&screen, 0, url.len() as u16 + 1), None);
        }
    }

    #[test]
    fn the_url_length_limit_is_independent_of_the_click_and_surrounding_text() {
        let mut screen = Screen::default();
        let prefix = "https://example.test/";
        let long_url = format!("{prefix}{}", "a".repeat(5000 - prefix.len()));
        screen.apply(frame(&[&long_url], true)).unwrap();
        for col in [0, 2500, 4999] {
            assert_eq!(link_at(&screen, 0, col), None, "column {col}");
        }

        let url = format!("{prefix}{}", "a".repeat(MAX_LINK_BYTES - prefix.len()));
        let before = "a".repeat(MAX_LINK_BYTES + 1);
        let line = format!("{before} <{url}> {before}");
        screen.apply(frame(&[&line], true)).unwrap();
        let start = before.len() + 2;
        let expected = Some(TestLink::Url(url.clone()));
        for col in [start, start + url.len() / 2, start + url.len() - 1] {
            assert_eq!(link_at(&screen, 0, col as u16), expected, "column {col}");
        }
    }

    #[test]
    fn paired_delimiters_preserve_internal_punctuation() {
        let mut screen = Screen::default();
        for (before, url, after) in [
            ("<", "https://example.test/report.", ">"),
            ("“", "https://example.test/path", "”"),
            ("‘", "https://example.test/path!", "’"),
            ("'", "https://example.test/path?", "'"),
            ("(", "https://example.test/a(b).,;:!?", ")."),
            ("see ", "https://example.test/a(b)", ").,;:!? next"),
            ("see ", "https://example.test/a)b(c)", "."),
        ] {
            let line = format!("{before}{url}{after}");
            screen.apply(frame(&[&line], true)).unwrap();
            let start = before.chars().count() as u16;
            for col in start..start + url.len() as u16 {
                assert_eq!(
                    link_at(&screen, 0, col),
                    Some(TestLink::Url(url.into())),
                    "{line}, column {col}"
                );
            }
            assert_eq!(
                link_at(&screen, 0, start + url.len() as u16),
                None,
                "{line}"
            );
        }
    }

    #[test]
    fn concealed_cells_cannot_start_a_new_url_token() {
        let mut screen = Screen::default();
        let line = "https://one.test/?next=https://two.test https://three.test";
        let mut snapshot = frame(&[line], true);
        snapshot.styles.push(Style {
            flags: style_flags::HIDDEN,
            ..snapshot.styles[0]
        });
        let start = line.find("https://two").unwrap();
        let end = line.find(' ').unwrap();
        for cell in &mut snapshot.lines[0].cells[..start] {
            cell.style = 1;
        }
        screen.apply(snapshot).unwrap();
        for col in start - 1..end {
            assert_eq!(link_at(&screen, 0, col as u16), None, "column {col}");
        }
        assert_eq!(
            link_at(&screen, 0, (end + 1) as u16),
            Some(TestLink::Url("https://three.test".into()))
        );
    }

    #[test]
    fn path_tokens_trim_delimiters_and_numeric_locations() {
        for (token, hit, expected) in [
            (
                "[/tmp/main.rs:42:7],",
                5,
                paths(&[
                    "/tmp/main.rs",
                    "/tmp/main.rs:42",
                    "/tmp/main.rs:42:7",
                    "[/tmp/main.rs:42:7]",
                    "[/tmp/main.rs:42:7],",
                ]),
            ),
            (
                "(./src/main.rs:12).",
                5,
                paths(&[
                    "./src/main.rs",
                    "./src/main.rs:12",
                    "(./src/main.rs:12)",
                    "(./src/main.rs:12).",
                ]),
            ),
            (
                "(./src/main.rs):12.",
                5,
                paths(&[
                    "./src/main.rs",
                    "(./src/main.rs)",
                    "(./src/main.rs):12",
                    "(./src/main.rs):12.",
                ]),
            ),
            (
                "../src/main.rs:",
                0,
                paths(&["../src/main.rs", "../src/main.rs:"]),
            ),
            ("<src/readme>", 1, paths(&["src/readme", "<src/readme>"])),
            ("<src/..>,", 6, paths(&["src/..", "<src/..>", "<src/..>,"])),
            ("main.rs:2", 8, path("main.rs:2")),
            ("src/file:part", 3, path("src/file:part")),
            ("/tmp/:42", 5, path("/tmp/:42")),
            ("/tmp/,", 5, path("/tmp/,")),
        ] {
            let mut screen = Screen::default();
            screen.apply(frame(&[token], true)).unwrap();
            assert_eq!(link_at(&screen, 0, hit), Some(expected), "{token}");
        }
        let mut screen = Screen::default();
        screen.apply(frame(&["(main.rs). "], true)).unwrap();
        for col in [0, 8] {
            assert_eq!(
                link_at(&screen, 0, col),
                Some(paths(&["(main.rs)", "(main.rs)."])),
                "column {col}"
            );
        }
        assert_eq!(link_at(&screen, 0, 9), Some(path("(main.rs).")));
        assert_eq!(link_at(&screen, 0, 10), None);
    }

    #[test]
    fn clicks_select_the_entire_token_or_quoted_span() {
        for (line, hit, expected) in [
            (r#"see "src/my file.rs:42""#, 11, path("src/my file.rs:42")),
            (r#"see "src/my file.rs:42""#, 7, path("src/my file.rs:42")),
            ("draft(1).rs", 6, path("draft(1).rs")),
            ("draft(1)).", 2, paths(&["draft(1))", "draft(1))."])),
            (
                "[draft[1]].",
                3,
                paths(&["draft[1]", "[draft[1]]", "[draft[1]]."]),
            ),
            ("([draft)(other])", 3, path("([draft)(other])")),
            ("(draft)(other)", 3, path("(draft)(other)")),
            ("Read(src/main.rs)", 7, path("Read(src/main.rs)")),
            ("Update(README.md)", 9, path("Update(README.md)")),
            ("Read('src/main.rs')", 8, path("src/main.rs")),
            ("'~/src':12;", 5, path("~/src")),
            (
                "file:///tmp/my%20file.rs:42:7#L1",
                14,
                path("/tmp/my file.rs"),
            ),
            (
                r#""file:///tmp/my file.rs:42""#,
                20,
                path("/tmp/my file.rs:42"),
            ),
            (r#"("file:///tmp/my file.rs")"#, 20, path("/tmp/my file.rs")),
            ("file:///tmp/%ED%95%9C%3A42%23", 14, path("/tmp/한:42#")),
        ] {
            let mut screen = Screen::default();
            screen.apply(frame(&[line], true)).unwrap();
            assert_eq!(link_at(&screen, 0, hit), Some(expected), "{line}");
        }
    }

    #[test]
    fn osc8_file_uri_opens_the_target_instead_of_the_label() {
        let mut screen = Screen::default();
        for (uri, expected) in [
            (
                "file://localhost/tmp/my%20file%23name.rs#L42",
                Some(path("/tmp/my file#name.rs")),
            ),
            (
                "file:///tmp/folder%20name/:42",
                Some(path("/tmp/folder name/:42")),
            ),
            ("file:///tmp/report:42#L1", Some(path("/tmp/report:42"))),
            (
                "file:///tmp/report?raw:42:7",
                Some(path("/tmp/report?raw:42:7")),
            ),
            ("file://remote/tmp/src/main.rs", None),
        ] {
            let mut linked = frame(&["src/main.rs"], true);
            linked.lines[0].links.push(Hyperlink {
                start_col: 0,
                end_col: 11,
                uri: uri.into(),
            });
            screen.apply(linked).unwrap();
            assert_eq!(link_at(&screen, 0, 4), expected, "{uri}");
        }
    }

    #[test]
    fn paths_cut_off_below_the_viewport_are_not_links() {
        let mut screen = Screen::default();
        let mut clipped = frame(&["ok.rs src/cut"], true);
        clipped.lines[0].wrap = LineWrap::AtLastCell;
        screen.apply(clipped).unwrap();
        assert_eq!(link_at(&screen, 0, 1), None);
        assert_eq!(link_at(&screen, 0, 8), None);
    }

    #[test]
    fn paths_cut_off_above_the_viewport_are_not_links() {
        let mut screen = Screen::default();
        let mut clipped = frame(&["src/cut", "off.rs ok.rs"], true);
        clipped.first_row_continues = true;
        clipped.lines[0].wrap = LineWrap::AtLastCell;
        let cols = clipped.cols;
        screen.apply(clipped).unwrap();
        assert_eq!(link_at(&screen, 0, 3), None);
        assert_eq!(link_at(&screen, 1, 1), None);
        assert_eq!(link_at(&screen, 1, 8), None);

        let mut update = frame(&[], false);
        update.cols = cols;
        update.rows = 2;
        screen.apply(update).unwrap();
        assert_eq!(
            link_at(&screen, 1, 1),
            Some(paths(&["src/cutoff.rs", "src/cutoff.rs ok.rs"]))
        );
    }

    #[test]
    fn a_quote_that_closes_inside_the_viewport_does_not_expose_its_clipped_path() {
        let mut clipped = frame(&[r#" tail/report.rs" "next report.rs""#], true);
        clipped.first_row_continues = true;
        let mut screen = Screen::default();
        screen.apply(clipped).unwrap();
        assert_eq!(link_at(&screen, 0, 8), None);
        assert_eq!(link_at(&screen, 0, 22), None);

        let mut clipped = frame(&[r#" tail/report.rs ""#], true);
        clipped.first_row_continues = true;
        screen.apply(clipped).unwrap();
        assert_eq!(link_at(&screen, 0, 8), None);
    }

    #[test]
    fn quotes_can_span_wraps_but_require_both_delimiters_on_the_logical_line() {
        let mut screen = Screen::default();
        let rows = ["see `src/my", " file.rs:42", ":7`"];
        let mut wrapped = frame(&rows, true);
        wrapped.lines[0].wrap = LineWrap::AtLastCell;
        wrapped.lines[1].wrap = LineWrap::AtLastCell;
        screen.apply(wrapped).unwrap();
        assert_eq!(link_at(&screen, 1, 0), Some(path("src/my file.rs:42:7")));
        screen.apply(frame(&rows, true)).unwrap();
        assert_eq!(link_at(&screen, 1, 0), None);
    }

    #[test]
    fn overlong_lines_with_unknown_quote_state_are_rejected() {
        let mut screen = Screen::default();
        let long_path = format!("src/{}", "é".repeat(MAX_LINK_BYTES / 2));
        let line = format!("{long_path} ok.rs");
        screen.apply(frame(&[&line], true)).unwrap();
        assert_eq!(link_at(&screen, 0, 0), None);
        assert_eq!(link_at(&screen, 0, 1024), None);
        assert_eq!(
            link_at(&screen, 0, (long_path.chars().count() + 1) as u16),
            None
        );
    }

    #[test]
    fn hard_wrapped_paths_are_candidates_from_either_piece() {
        let mut screen = Screen::default();
        let first = "/tmp/another-long-subdi";
        screen
            .apply(frame(&[first, "  rectory/notes.txt"], true))
            .unwrap();
        let path = PathBuf::from("/tmp/another-long-subdirectory/notes.txt");
        for (row, col) in [(0, 3), (1, 3)] {
            let resolved = resolve_link(&screen, row, col, &[path.to_str().unwrap()]).unwrap();
            assert_eq!(
                resolved,
                PathCandidate {
                    path: path.clone(),
                    spans: vec![
                        LinkSpan {
                            row: 0,
                            cols: 0..first.len() as u16
                        },
                        LinkSpan {
                            row: 1,
                            cols: 2..19
                        },
                    ]
                }
            );
        }
    }

    #[test]
    fn hard_wrapped_paths_keep_spaces_and_check_ambiguity_from_each_piece() {
        let mut snapshot = frame(&["/tmp/My Documents/", "notes.txt"], true);
        snapshot.cols = 20;
        let mut screen = Screen::default();
        screen.apply(snapshot).unwrap();
        let absolute = "/tmp/My Documents/notes.txt";
        let relative = "/work/Documents/notes.txt";
        for (row, col) in [(0, 3), (0, 7), (0, 12), (1, 3)] {
            assert_eq!(
                resolve_link(&screen, row, col, &[absolute]).map(|candidate| candidate.path),
                Some(absolute.into()),
                "hit at {row}:{col}"
            );
        }
        for (row, col) in [(0, 12), (1, 3)] {
            assert!(resolve_link(&screen, row, col, &[absolute, relative]).is_none());
        }
        screen
            .apply(frame(
                &["see \"/tmp/My Documents/", "  notes.txt\" extra"],
                true,
            ))
            .unwrap();
        for (row, col) in [(0, 8), (1, 6)] {
            assert_eq!(
                resolve_link(&screen, row, col, &[absolute, relative])
                    .map(|candidate| candidate.path),
                Some(absolute.into())
            );
        }
    }

    #[test]
    fn hard_wrapped_paths_respect_the_logical_line_limit() {
        let mut lines = vec!["/tmp/aaaaaaaaaa/"];
        lines.extend(["bbbbbbbbbbbbbbb/"; 7]);
        lines.push("notes.txt");
        let full_path = lines.concat();
        let parent = lines[..7].concat();
        let prefix = lines[..8].concat();
        let suffix = format!("/work/{}", lines[1..].concat());
        let existing = [
            full_path.as_str(),
            parent.as_str(),
            prefix.as_str(),
            suffix.as_str(),
            "/work/notes.txt",
        ];
        let mut screen = Screen::default();
        let mut snapshot = frame(&lines, true);
        snapshot.cols = 16;
        screen.apply(snapshot).unwrap();
        for row in 0..9 {
            assert!(
                resolve_link(&screen, row, 2, &existing).is_none(),
                "opened an incomplete path from row {row}"
            );
        }
        let mut snapshot = frame(&lines[..8], true);
        snapshot.cols = 16;
        screen.apply(snapshot).unwrap();
        for row in 0..8 {
            let candidate = resolve_link(&screen, row, 2, &existing).unwrap();
            assert_eq!(candidate.path, Path::new(&prefix));
            assert_eq!(candidate.spans.len(), 8);
        }
        lines[0] = "\"/tmp/aaaaaaaaa/";
        lines[7] = "bbbbbbbbbbbbbb/\"";
        let quoted = format!(
            "{}{}{}",
            &lines[0][1..],
            lines[1..7].concat(),
            &lines[7][..15]
        );
        screen.apply(frame(&lines[..8], true)).unwrap();
        for row in 0..8 {
            assert_eq!(
                resolve_link(&screen, row, 2, &[&quoted]).map(|candidate| candidate.path),
                Some(quoted.clone().into())
            );
        }
        let mut snapshot = frame(&lines, true);
        snapshot.cols = 16;
        screen.apply(snapshot).unwrap();
        for row in 0..9 {
            assert!(
                resolve_link(&screen, row, 2, &[&quoted, "/work/notes.txt"]).is_none(),
                "opened an incomplete quoted path from row {row}"
            );
        }
    }

    #[test]
    fn clipped_ninth_logical_line_blocks_the_eight_line_path() {
        let mut lines = vec!["/tmp/aaaaaaaaaa/"];
        lines.extend(["bbbbbbbbbbbbbbb/"; 7]);
        let prefix = lines.concat();
        lines.push("notes.txt detail");
        let mut snapshot = frame(&lines, true);
        snapshot.lines[8].wrap = LineWrap::AtLastCell;
        let mut screen = Screen::default();
        screen.apply(snapshot).unwrap();
        assert!(resolve_link(&screen, 0, 2, &[&prefix]).is_none());
    }

    #[test]
    fn clipped_neighbor_blocks_a_path_even_below_the_line_limit() {
        let mut screen = Screen::default();
        for tail in ["notes.txt r", "        abc"] {
            let mut snapshot = frame(&["/tmp/", tail], true);
            snapshot.lines[1].wrap = LineWrap::AtLastCell;
            screen.apply(snapshot).unwrap();
            assert!(resolve_link(&screen, 0, 2, &["/tmp/"]).is_none(), "{tail}");
        }

        let mut snapshot = frame(&["head prefix/", "/tmp/ok.txt"], true);
        snapshot.first_row_continues = true;
        screen.apply(snapshot).unwrap();
        assert!(resolve_link(&screen, 1, 2, &["/tmp/ok.txt"]).is_none());
    }

    #[test]
    fn a_clipped_neighbor_blocks_a_file_uri_with_trailing_punctuation() {
        let mut screen = Screen::default();
        let folder = "/tmp/fief-review";
        for uri in [
            "file:///tmp/fief-review,",
            "file:///tmp/fief-review.",
            "(file:///tmp/fief-review)",
            r#""file:///tmp/fief-review","#,
            r#"("file:///tmp/fief-review")"#,
            "file:///tmp/fief-review:42:7,",
        ] {
            let tail = "abcdefghijklmnopqrstuvwxyzabcd";
            let cols = 25.max(uri.len()) as u16;
            let mut snapshot = frame(&[uri, &tail[..usize::from(cols)]], true);
            snapshot.lines[1].wrap = LineWrap::AtLastCell;
            screen.apply(snapshot).unwrap();
            for col in 0..cols {
                assert_eq!(
                    resolve_link(&screen, 0, col, &[folder]),
                    None,
                    "{uri} at {col}"
                );
            }
        }

        screen
            .apply(frame(&["file:///tmp/fief-review,"], true))
            .unwrap();
        let candidate = resolve_link(&screen, 0, 8, &[folder]).unwrap();
        assert_eq!(candidate.path, Path::new(folder));
        assert_eq!(
            candidate.spans,
            [LinkSpan {
                row: 0,
                cols: 0..23
            }]
        );
    }

    #[test]
    fn clipped_neighbors_that_cannot_join_leave_the_fragment_available() {
        let mut screen = Screen::default();
        let file = "/tmp/ok.txt";
        let mut snapshot = frame(&[file, "short detail...."], true);
        snapshot.lines[1].wrap = LineWrap::AtLastCell;
        screen.apply(snapshot).unwrap();
        assert_eq!(
            resolve_link(&screen, 0, 2, &[file]).unwrap().path,
            Path::new(file)
        );

        let mut snapshot = frame(&["head", file], true);
        snapshot.cols = 16;
        snapshot.first_row_continues = true;
        screen.apply(snapshot).unwrap();
        assert_eq!(
            resolve_link(&screen, 1, 2, &[file]).unwrap().path,
            Path::new(file)
        );
    }

    #[test]
    fn a_join_at_the_line_limit_does_not_block_a_separate_quoted_path() {
        let mut lines = vec!["bbbbbbbbbbbbbbb/"; 8];
        lines.push("x \"/tmp/ok.txt\"");
        let mut screen = Screen::default();
        screen.apply(frame(&lines, true)).unwrap();
        let file = "/tmp/ok.txt";
        for col in 0..16 {
            let expected = (3..14).contains(&col).then(|| PathCandidate {
                path: file.into(),
                spans: vec![LinkSpan {
                    row: 8,
                    cols: 3..14,
                }],
            });
            assert_eq!(resolve_link(&screen, 8, col, &[file]), expected, "{col}");
        }
    }

    fn resolve_link(
        screen: &Screen,
        row: u16,
        col: u16,
        existing: &[&str],
    ) -> Option<PathCandidate> {
        let ScreenLink::Paths(candidates) = screen.link_at(row, col).target? else {
            panic!("expected path candidates");
        };
        candidates
            .resolve(
                Some(Path::new("/work")),
                Path::new("/home"),
                |path| {
                    existing
                        .iter()
                        .any(|entry| path == Path::new(entry))
                        .then_some(())
                        .ok_or_else(|| io::ErrorKind::NotFound.into())
                },
                || true,
            )
            .map(|(candidate, ())| candidate)
    }

    #[test]
    fn link_row_changes_include_joined_path_rows_and_checked_boundaries() {
        let first = "see /tmp/long-directory-name-for-wrapping-";
        let mut initial = frame(&["before", first, "  notes.txt", "small", "status"], true);
        initial.cols = first.len() as u16 + 3;
        let mut screen = Screen::default();
        screen.apply(initial.clone()).unwrap();

        initial.full = false;
        for (row, col, expected) in [(1, 8, 0..=3), (2, 4, 1..=3)] {
            let hit = screen.link_at(row, col);
            assert_eq!(hit.rows, expected);
            let path = "/tmp/long-directory-name-for-wrapping-notes.txt";
            assert_eq!(
                resolve_link(&screen, row, col, &[path]).unwrap().path,
                Path::new(path)
            );
            for changed in 0..initial.rows {
                let mut update = initial.clone();
                update.lines.retain(|line| line.row == changed);
                update.lines[0].cells[0].ch = 'X';
                let changes = screen.clone().apply(update).unwrap();
                assert_eq!(
                    changes.links_changed(&hit.rows),
                    expected.contains(&changed),
                    "hit row {row}, changed row {changed}"
                );
            }
        }
    }

    #[test]
    fn link_row_changes_include_automatic_wraps_and_their_start_boundary() {
        let mut initial = frame(&["before", "http://site.", "dev/partial", "status"], true);
        initial.lines[1].wrap = LineWrap::AtLastCell;
        let mut screen = Screen::default();
        screen.apply(initial).unwrap();

        for row in [1, 2] {
            let hit = screen.link_at(row, 3);
            assert!(matches!(hit.target, Some(ScreenLink::Url { .. })));
            assert_eq!(hit.rows, 0..=2);
        }
    }

    #[test]
    fn link_context_changes_invalidate_without_changed_rows() {
        let mut initial = frame(&["see notes.txt here"], true);
        initial.history_size = 20;
        let mut screen = Screen::default();
        screen.apply(initial.clone()).unwrap();
        let hit = screen.link_at(0, 6);
        initial.full = false;
        initial.lines.clear();
        assert!(
            !screen
                .clone()
                .apply(initial.clone())
                .unwrap()
                .links_changed(&hit.rows)
        );

        let changes: [fn(&mut Frame); 4] = [
            |frame| frame.cols += 1,
            |frame| frame.rows += 1,
            |frame| frame.first_row_continues = true,
            |frame| frame.cwd = Some("/work".into()),
        ];
        for change in changes {
            let mut update = initial.clone();
            change(&mut update);
            assert!(
                screen
                    .clone()
                    .apply(update)
                    .unwrap()
                    .links_changed(&hit.rows)
            );
        }
        initial.display_offset += 1;
        initial.history_size += 1;
        assert!(
            !screen
                .clone()
                .apply(initial.clone())
                .unwrap()
                .links_changed(&hit.rows)
        );
        initial.cwd_change_line = initial.history_size;
        assert!(screen.apply(initial).unwrap().links_changed(&hit.rows));
    }

    #[test]
    fn word_wrapped_paths_win_over_existing_fragments_and_trim_sentence_punctuation() {
        let first = "see /tmp/long-directory-name-for-wrapping-";
        let second = "  tests/notes.txt and /Applications/";
        let third = "  Utilities.";
        let mut prepared = frame(&[first, second, third], true);
        prepared.cols = first.len() as u16 + 3;
        let mut screen = Screen::default();
        screen.apply(prepared).unwrap();
        let file = "/tmp/long-directory-name-for-wrapping-tests/notes.txt";
        let folder = "/Applications/Utilities";
        let existing = [
            file,
            folder,
            "/Applications/",
            "/tmp/long-directory-name-for-wrapping-",
        ];
        for (positions, path, spans) in [
            (
                [(0, 8), (1, 4)],
                file,
                [(0, 4..first.len() as u16), (1, 2..17)],
            ),
            (
                [(1, 25), (2, 4)],
                folder,
                [(1, 22..second.len() as u16), (2, 2..11)],
            ),
        ] {
            for (row, col) in positions {
                let resolved = resolve_link(&screen, row, col, &existing).unwrap();
                assert_eq!(resolved.path, Path::new(path));
                assert_eq!(
                    resolved.spans,
                    spans.clone().map(|(row, cols)| LinkSpan { row, cols })
                );
            }
        }
        assert_eq!(
            resolve_link(&screen, 1, 25, &["/Applications/"])
                .unwrap()
                .path,
            Path::new("/Applications/")
        );
        assert!(
            resolve_link(
                &screen,
                1,
                25,
                &[folder, "/Applications/ Utilities", "/Applications/"]
            )
            .is_none()
        );
    }

    #[test]
    fn a_three_line_path_allows_a_space_at_one_break_and_no_space_at_the_other() {
        let lines = ["find /tmp/part-", "  one-of-a-long", "  name.txt,"];
        let mut screen = Screen::default();
        screen.apply(frame(&lines, true)).unwrap();
        let path = "/tmp/part-one-of-a-long name.txt";
        for (row, col) in [(0, 7), (1, 4), (2, 4)] {
            let result = resolve_link(&screen, row, col, &[path]).unwrap();
            assert_eq!(result.path, Path::new(path));
            assert_eq!(
                result.spans,
                vec![
                    LinkSpan {
                        row: 0,
                        cols: 5..15
                    },
                    LinkSpan {
                        row: 1,
                        cols: 2..15
                    },
                    LinkSpan {
                        row: 2,
                        cols: 2..10
                    },
                ]
            );
        }
    }

    #[test]
    fn an_over_limit_chain_produces_no_link_target() {
        let mut snapshot = frame(&["/abcdefghijklm/"; 30], true);
        snapshot.cols = 16;
        let mut screen = Screen::default();
        screen.apply(snapshot).unwrap();
        for row in 0..30 {
            assert!(screen.link_at(row, 2).target.is_none(), "row {row}");
        }
    }

    #[test]
    fn a_multiword_hit_line_can_end_one_join_and_start_another() {
        let lines = [
            "/tmp/parent/",
            "aaaaaaaaaaa/",
            "bbbbbbbbbbb/",
            "ccccccccccc/",
            "left /right/",
            "ddddddddddd/",
            "eeeeeeeeeee/",
            "fffffffffff/",
            "ggggggggggg/",
        ];
        let mut screen = Screen::default();
        screen.apply(frame(&lines, true)).unwrap();
        let left = format!("{}left", lines[..4].concat());
        let right = format!("/right/{}", lines[5..].concat());
        for (col, expected) in [(2, &left), (7, &right)] {
            let candidate = resolve_link(&screen, 4, col, &[&left, &right]).unwrap();
            assert_eq!(candidate.path, Path::new(expected));
            assert_eq!(candidate.spans.len(), 5);
        }
    }

    #[test]
    fn a_joined_path_spans_explicit_breaks_and_automatic_wraps() {
        let mut snapshot = frame(&["/tmp/parent/", "abcdefghijkl", "mnop.txt"], true);
        snapshot.lines[1].wrap = LineWrap::AtLastCell;
        let mut screen = Screen::default();
        screen.apply(snapshot).unwrap();
        let path = "/tmp/parent/abcdefghijklmnop.txt";
        for row in 0..3 {
            let candidate = resolve_link(&screen, row, 2, &[path])
                .unwrap_or_else(|| panic!("full path unavailable from row {row}"));
            assert_eq!(candidate.path, Path::new(path));
            assert_eq!(
                candidate.spans,
                [0..12, 0..12, 0..8]
                    .into_iter()
                    .enumerate()
                    .map(|(row, cols)| LinkSpan {
                        row: row as u16,
                        cols
                    })
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn a_joined_path_can_trim_a_location_on_its_own_wrapped_row() {
        let mut snapshot = frame(
            &["/tmp/parent/", "abcdefghijkl", "mnopqrst.txt", ":42:5"],
            true,
        );
        snapshot.lines[1].wrap = LineWrap::AtLastCell;
        snapshot.lines[2].wrap = LineWrap::AtLastCell;
        let mut screen = Screen::default();
        screen.apply(snapshot).unwrap();
        let file = "/tmp/parent/abcdefghijklmnopqrst.txt";
        for row in 0..3 {
            let candidate = resolve_link(&screen, row, 2, &[file]).unwrap();
            assert_eq!(candidate.path, Path::new(file));
            assert_eq!(
                candidate.spans,
                [0, 1, 2].map(|row| LinkSpan { row, cols: 0..12 })
            );
        }
    }

    #[test]
    fn two_existing_paths_with_the_same_logical_lines_are_ambiguous() {
        let mut lines = ["abcdefghijkl"; 9];
        lines[0] = "/tmp/parent/";
        lines[8] = " another";
        let mut snapshot = frame(&lines, true);
        for line in &mut snapshot.lines[1..8] {
            line.wrap = LineWrap::AtLastCell;
        }
        let mut screen = Screen::default();
        screen.apply(snapshot).unwrap();
        let path = format!("/tmp/parent/{}", "abcdefghijkl".repeat(7));
        let longer = format!("{path} another");
        for row in 0..8 {
            let candidate = resolve_link(&screen, row, 2, &[&path]).unwrap();
            assert_eq!(candidate.path, Path::new(&path));
            assert_eq!(candidate.spans.len(), 8);
            assert!(
                resolve_link(&screen, row, 2, &[&path, &longer]).is_none(),
                "selected one of two paths from row {row}"
            );
        }
    }

    #[test]
    fn a_joined_path_before_wrapped_prose_only_underlines_the_path() {
        let prose =
            b"notes.txt requires administrator authorization before synchronizing configurations";
        let mut lines = vec!["/tmp/"];
        lines.extend(
            prose
                .chunks(11)
                .map(|row| std::str::from_utf8(row).unwrap()),
        );
        let mut snapshot = frame(&lines, true);
        let last_row = snapshot.lines.len() - 1;
        for line in &mut snapshot.lines[1..last_row] {
            line.wrap = LineWrap::AtLastCell;
        }
        let mut screen = Screen::default();
        screen.apply(snapshot).unwrap();
        let file = "/tmp/notes.txt";
        for (row, col) in [(0, 2), (1, 2)] {
            let candidate = resolve_link(&screen, row, col, &[file])
                .unwrap_or_else(|| panic!("path unavailable from row {row}"));
            assert_eq!(candidate.path, Path::new(file));
            assert_eq!(
                candidate.spans,
                [0..5, 0..9]
                    .into_iter()
                    .enumerate()
                    .map(|(row, cols)| LinkSpan {
                        row: row as u16,
                        cols,
                    })
                    .collect::<Vec<_>>()
            );
        }
        assert!(resolve_link(&screen, 1, 10, &[file]).is_none());
        assert!(resolve_link(&screen, 2, 0, &[file]).is_none());
    }

    #[test]
    fn a_three_line_path_wins_over_its_existing_two_line_parent() {
        let mut screen = Screen::default();
        screen
            .apply(frame(&["/tmp/x/aaa-", "bbb/ccc/", "file.txt"], true))
            .unwrap();
        let file = "/tmp/x/aaa-bbb/ccc/file.txt";
        let parent = "/tmp/x/aaa-bbb/ccc/";
        for row in 0..3 {
            let candidate = resolve_link(&screen, row, 2, &[file, parent])
                .unwrap_or_else(|| panic!("three-line path unavailable from row {row}"));
            assert_eq!(candidate.path, Path::new(file));
        }
    }

    #[test]
    fn two_existing_paths_with_the_most_logical_lines_are_ambiguous() {
        let mut screen = Screen::default();
        screen
            .apply(frame(&["/tmp/x/aaa-", "bbb/ccc/", "file.txt"], true))
            .unwrap();
        let existing = [
            "/tmp/x/aaa-bbb/ccc/",
            "/tmp/x/aaa-bbb/ccc/file.txt",
            "/tmp/x/aaa-bbb/ccc/ file.txt",
        ];
        for row in 0..3 {
            assert!(resolve_link(&screen, row, 2, &existing).is_none());
        }
    }

    #[test]
    fn short_listings_and_exactly_fitting_words_do_not_join() {
        for cols in [14, 80] {
            let mut prepared = frame(&["docs/", "README.md"], true);
            prepared.cols = cols;
            let mut screen = Screen::default();
            screen.apply(prepared).unwrap();
            let existing = ["/work/docs/README.md"];
            assert!(resolve_link(&screen, 0, 3, &existing).is_none());
            assert!(resolve_link(&screen, 1, 3, &existing).is_none());
        }
    }

    #[test]
    fn links_span_automatic_wraps_but_stop_at_explicit_line_breaks() {
        let mut screen = Screen::default();
        let rows = ["src/long", "name.rs:", "42:7.", "next.rs"];
        let mut wrapped = frame(&rows, true);
        wrapped.lines[0].wrap = LineWrap::AtLastCell;
        wrapped.lines[1].wrap = LineWrap::AtLastCell;
        screen.apply(wrapped).unwrap();
        for (row, col) in [(0, 0), (1, 2)] {
            assert_eq!(
                link_at(&screen, row, col),
                Some(paths(&[
                    "src/longname.rs",
                    "src/longname.rs:42",
                    "src/longname.rs:42:7",
                    "src/longname.rs:42:7.",
                ]))
            );
        }
        assert_eq!(
            link_at(&screen, 2, 3),
            Some(paths(&["src/longname.rs:42:7", "src/longname.rs:42:7."]))
        );
        assert_eq!(link_at(&screen, 2, 4), Some(path("src/longname.rs:42:7.")));
        assert_eq!(link_at(&screen, 3, 3), Some(path("next.rs")));

        screen
            .apply(frame(&["src/long", "name.rss"], true))
            .unwrap();
        assert_eq!(link_at(&screen, 0, 2), Some(path("src/long")));
        assert_eq!(link_at(&screen, 1, 3), Some(path("name.rss")));
    }

    #[test]
    fn wrapped_plain_urls_and_explicit_web_links_open_web_urls() {
        let mut screen = Screen::default();
        let mut wrapped = frame(&["https://", "site.dev"], true);
        wrapped.lines[0].wrap = LineWrap::AtLastCell;
        screen.apply(wrapped).unwrap();
        for (row, col) in [(0, 3), (1, 5)] {
            assert_eq!(
                link_at(&screen, row, col),
                Some(TestLink::Url("https://site.dev".into()))
            );
        }

        let mut linked = frame(&["src/main.rs"], true);
        linked.lines[0].links.push(Hyperlink {
            start_col: 0,
            end_col: 11,
            uri: "https://site.dev/osc8".into(),
        });
        screen.apply(linked).unwrap();
        assert_eq!(
            link_at(&screen, 0, 4),
            Some(TestLink::Url("https://site.dev/osc8".into()))
        );
    }

    #[test]
    fn a_plain_url_joins_soft_wrapped_rows_and_stops_at_a_hard_break() {
        let mut screen = Screen::default();
        let mut wrapped = frame(
            &["see https://site.dev/p", "ull/42?x=1#discussion.", "next"],
            true,
        );
        wrapped.lines[0].wrap = LineWrap::AtLastCell;
        screen.apply(wrapped).unwrap();
        let expected = Some(TestLink::Url(
            "https://site.dev/pull/42?x=1#discussion".into(),
        ));
        for col in 4..22 {
            assert_eq!(link_at(&screen, 0, col), expected);
        }
        for col in 0..21 {
            assert_eq!(link_at(&screen, 1, col), expected);
        }
        assert_eq!(link_at(&screen, 1, 21), None);
    }

    #[test]
    fn clipping_any_row_of_a_wrapped_plain_url_blocks_clicks_on_both_rows() {
        let mut screen = Screen::default();
        let mut wrapped = frame(&["http://site.", "dev/partial"], true);
        wrapped.lines[0].wrap = LineWrap::AtLastCell;
        screen.apply(wrapped.clone()).unwrap();
        let expected = Some(TestLink::Url("http://site.dev/partial".into()));
        assert_eq!(link_at(&screen, 0, 3), expected);
        assert_eq!(link_at(&screen, 1, 3), expected);

        for (clipped_above, clipped_below) in [(true, false), (false, true)] {
            wrapped.first_row_continues = clipped_above;
            wrapped.lines[1].wrap = if clipped_below {
                LineWrap::AtLastCell
            } else {
                LineWrap::None
            };
            screen.apply(wrapped.clone()).unwrap();
            assert_eq!(link_at(&screen, 0, 3), None);
            assert_eq!(link_at(&screen, 1, 3), None);
        }
    }

    #[test]
    fn paths_preserve_wide_and_combining_characters_across_row_edges() {
        let mut screen = Screen::default();
        let mut wrapped = frame(&["src/ ", "한 e.x"], true);
        wrapped.styles.extend([
            Style {
                flags: style_flags::WIDE,
                ..wrapped.styles[0]
            },
            Style {
                flags: style_flags::WIDE_SPACER,
                ..wrapped.styles[0]
            },
        ]);
        wrapped.lines[0].wrap = LineWrap::BeforeWideChar;
        wrapped.lines[1].cells[0].style = 1;
        wrapped.lines[1].cells[1].style = 2;
        wrapped.lines[1].zerowidth.push((2, "\u{301}".into()));
        screen.apply(wrapped).unwrap();
        for (row, col) in [(0, 2), (1, 0), (1, 1), (1, 4)] {
            assert_eq!(link_at(&screen, row, col), Some(path("src/한e\u{301}.x")));
        }
        assert_eq!(link_at(&screen, 0, 4), None);
    }

    #[test]
    fn paths_resolve_against_their_own_base_directory() {
        let cwd = Path::new("/project/src");
        let home = Path::new("/srv/test");
        assert_eq!(
            resolve_file_path(Path::new("/tmp/file"), None, home),
            Some("/tmp/file".into())
        );
        assert_eq!(
            resolve_file_path(Path::new("~/file"), None, home),
            Some("/srv/test/file".into())
        );
        assert_eq!(
            resolve_file_path(Path::new("../file.rs"), Some(cwd), home),
            Some("/project/src/../file.rs".into())
        );
        assert_eq!(resolve_file_path(Path::new("main.rs"), None, home), None);
    }
}

pub fn selected_text_color(theme: &Theme, foreground: u32) -> u32 {
    if contrast_ratio(foreground, theme.selection) < MIN_TEXT_CONTRAST {
        theme.terminal_foreground
    } else {
        foreground
    }
}

#[cfg(test)]
mod selection_color_tests {
    use super::*;
    use fief_core::theme::Appearance;

    #[test]
    fn selection_uses_terminal_foreground_for_default_inverse_text() {
        for appearance in [Appearance::Light, Appearance::Dark] {
            let theme = appearance.theme();
            assert_eq!(
                selected_text_color(theme, theme.terminal_background),
                theme.terminal_foreground,
                "{appearance:?}"
            );
        }
    }

    #[test]
    fn selection_keeps_text_colors_with_sufficient_contrast() {
        for (appearance, index) in [(Appearance::Light, 9), (Appearance::Dark, 14)] {
            let theme = appearance.theme();
            let foreground = theme.indexed(index);
            assert!(contrast_ratio(foreground, theme.selection) >= 4.5);
            assert_ne!(foreground, theme.terminal_foreground);
            assert_eq!(selected_text_color(theme, foreground), foreground);
        }
    }
}
