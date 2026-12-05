use super::{Metrics, TerminalPane};
use crate::theme::hsla;
use fief_core::{
    protocol::{CursorShape, Style, style_flags},
    theme::Theme,
};
use fief_model::screen::{Row, selected_text_color};
use gpui::{
    App, Bounds, FontStyle, FontWeight, PaintQuad, Pixels, Point, ShapedLine, SharedString,
    StrikethroughStyle, TextAlign, TextRun, UnderlineStyle, Window, fill, font, outline, point, px,
    size,
};
use std::{ops::Range, rc::Rc};

const SCROLL_THUMB_WIDTH: Pixels = px(4.0);
const SCROLL_THUMB_MIN: Pixels = px(12.0);

#[derive(Default)]
pub(super) struct RowPaintCache {
    font: Option<(SharedString, Metrics)>,
    rows: Vec<RowPaint>,
}

#[derive(Default)]
struct RowPaint {
    revision: u64,
    plain: Option<Rc<PreparedRow>>,
    highlighted: Option<(Highlights, Rc<PreparedRow>)>,
}

#[derive(PartialEq, Eq)]
struct Highlights {
    selection: Option<(u16, u16)>,
    link: Option<Range<u16>>,
    selection_colors: (u32, u32),
}

#[derive(Default)]
struct PreparedRow {
    backgrounds: Vec<PaintQuad>,
    text: Vec<(Pixels, ShapedLine)>,
}

pub(super) struct PaintPlan {
    rows: Vec<Rc<PreparedRow>>,
    origin: Point<Pixels>,
    overlay: Vec<PaintQuad>,
    overlay_lines: Vec<(Point<Pixels>, ShapedLine)>,
    line_height: Pixels,
}

impl PaintPlan {
    pub(super) fn paint(self, window: &mut Window, cx: &mut App) {
        for (index, row) in self.rows.iter().enumerate() {
            let y = self.line_height * index as f32;
            for quad in &row.backgrounds {
                let mut quad = quad.clone();
                quad.bounds.origin = self.origin + point(quad.bounds.origin.x, y);
                window.paint_quad(quad);
            }
        }
        for (index, row) in self.rows.iter().enumerate() {
            let y = self.line_height * index as f32;
            for (x, line) in &row.text {
                let _ = line.paint(
                    self.origin + point(*x, y),
                    self.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
        }
        for quad in self.overlay {
            window.paint_quad(quad);
        }
        for (origin, line) in self.overlay_lines {
            let _ = line.paint(origin, self.line_height, TextAlign::Left, None, window, cx);
        }
    }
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

fn prepare_row(
    row: &Row,
    highlight: Option<&Highlights>,
    font_family: &SharedString,
    metrics: Metrics,
    window: &Window,
    theme: &Theme,
) -> Rc<PreparedRow> {
    let mut prepared = PreparedRow::default();
    let mut background: Option<(u16, u32)> = None;
    let mut batch = String::new();
    let mut batch_style: Option<(Style, u16)> = None;
    let mut marks = row.zerowidth.iter().peekable();
    let x = |col| metrics.cell_width * f32::from(col);
    let flush_background = |(start, color), end| {
        fill(
            Bounds::new(
                point(x(start), px(0.0)),
                size(x(end - start), metrics.cell_height),
            ),
            hsla(color),
        )
    };
    let flush_text = |(style, start): (Style, u16), batch: &mut String, grid: bool| {
        if grid && style.flags & (style_flags::ANY_UNDERLINE | style_flags::STRIKEOUT) == 0 {
            batch.truncate(batch.trim_end_matches(' ').len());
        }
        if batch.is_empty() {
            return None;
        }
        let run = text_run(font_family, batch.len(), &style, style.fg);
        let line = shape(window, std::mem::take(batch), run, metrics, grid);
        Some((x(start), line))
    };
    for (col, cell) in row.cells.iter().enumerate() {
        let col = col as u16;
        let selected = highlight
            .and_then(|highlight| highlight.selection)
            .is_some_and(|(start, end)| col >= start && col <= end);
        let mut style = cell.style;
        let color = if selected {
            Some(theme.selection)
        } else {
            style.bg
        };
        if color != background.map(|(_, color)| color) {
            if let Some(previous) = background {
                prepared.backgrounds.push(flush_background(previous, col));
            }
            background = color.map(|color| (col, color));
        }

        while marks.next_if(|(at, _)| *at < col).is_some() {}
        let flags = style.flags;
        if flags & style_flags::WIDE_SPACER != 0 {
            continue;
        }
        let hidden = flags & style_flags::HIDDEN != 0;
        let wide = flags & style_flags::WIDE != 0;
        if !hidden {
            if selected {
                style.fg = selected_text_color(theme, style.fg);
            }
            if highlight
                .and_then(|highlight| highlight.link.as_ref())
                .is_some_and(|link| link.contains(&col))
            {
                style.flags |= style_flags::UNDERLINE;
            }
        }
        if (hidden || wide || batch_style.is_some_and(|(current, _)| current != style))
            && let Some(previous) = batch_style.take()
        {
            prepared.text.extend(flush_text(previous, &mut batch, true));
        }
        if hidden {
            continue;
        }
        if !wide
            && batch_style.is_none()
            && cell.ch == ' '
            && style.flags & (style_flags::ANY_UNDERLINE | style_flags::STRIKEOUT) == 0
        {
            while marks
                .next_if(|(at, mark)| *at == col && mark.is_empty())
                .is_some()
            {}
            if !marks.peek().is_some_and(|(at, _)| *at == col) {
                continue;
            }
        }
        batch.push(cell.ch);
        while let Some((_, mark)) = marks.next_if(|(at, _)| *at == col) {
            batch.push_str(mark);
        }
        if wide {
            prepared
                .text
                .extend(flush_text((style, col), &mut batch, false));
        } else {
            batch_style = Some((style, batch_style.map_or(col, |(_, start)| start)));
        }
    }
    if let Some(previous) = background {
        prepared
            .backgrounds
            .push(flush_background(previous, row.cells.len() as u16));
    }
    if let Some(previous) = batch_style {
        prepared.text.extend(flush_text(previous, &mut batch, true));
    }
    Rc::new(prepared)
}

impl TerminalPane {
    pub(super) fn build_plan(
        &mut self,
        metrics: Metrics,
        bounds: Bounds<Pixels>,
        focused: bool,
        window: &Window,
        theme: &Theme,
    ) -> PaintPlan {
        let screen = &self.screen;
        let font_family = &self.terminal_font_family;
        let marked_text = self.marked_text.text();
        let colors = screen.colors(theme);
        let cache = &mut self.row_paint;
        if !cache
            .font
            .as_ref()
            .is_some_and(|(family, previous)| family == font_family && *previous == metrics)
        {
            cache.rows.clear();
            cache.font = Some((font_family.clone(), metrics));
        }
        cache.rows.resize_with(screen.rows.len(), RowPaint::default);
        let mut hover_spans = self.links.spans().iter().peekable();
        let rows = screen
            .rows
            .iter()
            .zip(&mut cache.rows)
            .enumerate()
            .map(|(index, (row, cached))| {
                let index = index as u16;
                if cached.revision != row.paint_revision() {
                    *cached = RowPaint {
                        revision: row.paint_revision(),
                        ..RowPaint::default()
                    };
                }
                let link = hover_spans
                    .next_if(|span| span.row == index)
                    .map(|span| span.cols.clone());
                let selection = screen.selection.and_then(|span| {
                    (span.start.0..=span.end.0).contains(&index).then(|| {
                        let start = if index == span.start.0 {
                            span.start.1
                        } else {
                            0
                        };
                        let end = if index == span.end.0 {
                            span.end.1
                        } else {
                            u16::MAX
                        };
                        (start, end)
                    })
                });
                if selection.is_none() && link.is_none() {
                    cached.highlighted = None;
                    return cached
                        .plain
                        .get_or_insert_with(|| {
                            prepare_row(row, None, font_family, metrics, window, theme)
                        })
                        .clone();
                }
                let highlight = Highlights {
                    selection,
                    link,
                    selection_colors: (theme.selection, theme.terminal_foreground),
                };
                if let Some((previous, prepared)) = &cached.highlighted
                    && *previous == highlight
                {
                    return prepared.clone();
                }
                let prepared =
                    prepare_row(row, Some(&highlight), font_family, metrics, window, theme);
                cached.highlighted = Some((highlight, prepared.clone()));
                prepared
            })
            .collect();
        let mut plan = PaintPlan {
            rows,
            origin: bounds.origin,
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
                                for (_, mark) in
                                    screen.rows[usize::from(cursor.row)].marks_at(cursor.col)
                                {
                                    text.push_str(mark);
                                }
                                let run = text_run(
                                    font_family,
                                    text.len(),
                                    &cell.style,
                                    colors.background,
                                );
                                let line = shape(window, text, run, metrics, false);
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
}
