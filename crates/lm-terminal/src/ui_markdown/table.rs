use std::ops::Range;

use pulldown_cmark::Alignment;

use super::{
    BlockPosition, Row, Span, Style, display_width, push_run, push_span,
    text::{self, BreakSpace, Cluster, Text},
};

const MIN_READABLE_WIDTH: usize = 4;
const SEPARATOR_WIDTH: usize = 3; // Space, │, space.
const DIM: Style = Style {
    dim: true,
    bold: false,
    italic: false,
    underlined: false,
    crossed_out: false,
    heading_level: None,
};

#[derive(Clone, Debug, Default)]
struct Cell {
    spans: Vec<Span>,
    width: usize,
    widest: usize,
}

type Cells = Vec<Cell>;

#[derive(Clone, Debug)]
pub(super) struct Table {
    alignments: Vec<Alignment>,
    columns: Vec<Column>,
    header: Cells,
    body: Vec<Cells>,
    content_bytes: usize,
}

pub(super) struct TableBuilder {
    table: Table,
    row: Cells,
    cell: Vec<Span>,
    column: usize,
}

impl TableBuilder {
    pub(super) fn new(alignments: Vec<Alignment>) -> Self {
        let columns = vec![
            Column {
                minimum: 1,
                natural: 1,
                widest: 0
            };
            alignments.len()
        ];
        Self {
            table: Table {
                alignments,
                columns,
                header: Vec::new(),
                body: Vec::new(),
                content_bytes: 0,
            },
            row: Vec::new(),
            cell: Vec::new(),
            column: 0,
        }
    }

    pub(super) fn push(&mut self, text: &str, style: Style, preserve_space: bool) {
        push_run(&mut self.cell, text, style, preserve_space);
    }

    pub(super) fn finish_cell(&mut self) {
        // Materialize interior gaps only when a later cell makes them relevant.
        if !self.cell.is_empty() {
            let spans = std::mem::take(&mut self.cell);
            let (width, widest) = text::measure(&spans);
            let column = &mut self.table.columns[self.column];
            column.natural = column.natural.max(width);
            column.widest = column.widest.max(widest);
            self.table.content_bytes += spans.iter().map(|span| span.text.len()).sum::<usize>();
            self.row.resize_with(self.column, Cell::default);
            self.row.push(Cell {
                spans,
                width,
                widest,
            });
        }
        self.column += 1;
    }

    pub(super) fn finish_header(&mut self) {
        self.table.header = self.take_row();
    }

    pub(super) fn finish_row(&mut self) {
        let row = self.take_row();
        self.table.body.push(row);
    }

    fn take_row(&mut self) -> Cells {
        self.column = 0;
        std::mem::take(&mut self.row)
    }

    pub(super) fn finish(mut self) -> Table {
        for column in &mut self.table.columns {
            column.minimum = column
                .minimum
                .max(column.widest)
                .max(MIN_READABLE_WIDTH.min(column.natural));
        }
        self.table
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Column {
    minimum: usize,
    natural: usize,
    widest: usize,
}

fn allocate(columns: &[Column], budget: usize) -> Option<Vec<usize>> {
    if columns.iter().map(|col| col.minimum).sum::<usize>() > budget {
        return None;
    }
    if columns.iter().map(|col| col.natural).sum::<usize>() <= budget {
        return Some(columns.iter().map(|col| col.natural).collect());
    }

    // Find the highest common water level that fits, clamping each column to
    // its bounds. This redistributes space from short columns without taking
    // space from any column's minimum or iterating over individual cells.
    let at_level = |col: &Column, level: usize| level.clamp(col.minimum, col.natural);
    let (mut low, mut high) = (0, budget);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if columns.iter().map(|col| at_level(col, mid)).sum::<usize>() <= budget {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let mut widths: Vec<_> = columns.iter().map(|col| at_level(col, low)).collect();
    let mut leftover = budget - widths.iter().sum::<usize>();
    for (width, col) in widths.iter_mut().zip(columns) {
        if leftover == 0 {
            break;
        }
        if *width == low && *width < col.natural {
            *width += 1;
            leftover -= 1;
        }
    }
    Some(widths)
}

impl Table {
    fn records(&self) -> impl Iterator<Item = (BlockPosition, &[Cell])> {
        std::iter::once((BlockPosition::TableHeader, self.header.as_slice())).chain(
            self.body
                .iter()
                .enumerate()
                .map(|(index, cells)| (BlockPosition::TableBody(index), cells.as_slice())),
        )
    }

    pub(super) fn rows<'a>(
        &'a self,
        initial: &'a str,
        continuation: &'a str,
        width: usize,
    ) -> impl Iterator<Item = Row> + 'a {
        let mut layout = Layout::new(initial, continuation, width);
        let gutters = self.alignments.len().saturating_sub(1);
        let decoration = layout.prefix_width() + gutters * SEPARATOR_WIDTH;
        let grid = width
            .checked_sub(decoration)
            .and_then(|budget| allocate(&self.columns, budget))
            .filter(|widths| self.grid_is_reasonable(widths, decoration, gutters));
        self.records().flat_map(move |(part, cells)| {
            if let Some(widths) = &grid {
                let mut rows = self.grid_record(&mut layout, part, cells, widths);
                if part == BlockPosition::TableHeader {
                    rows.push(layout.divider(widths));
                }
                rows
            } else {
                layout.compact_record(part, cells)
            }
        })
    }

    fn grid_is_reasonable(&self, widths: &[usize], decoration: usize, gutters: usize) -> bool {
        // Charge for the full rectangle, even for missing cells. The extra
        // gutter weight accounts for the separate styled runs on either side.
        let line_cost = widths.iter().sum::<usize>() + decoration + 2 * gutters;
        let input = self.content_bytes + self.body.len() + self.columns.len();
        let allowance = 4096usize.saturating_add(input.saturating_mul(8));
        let mut lines_left = allowance / line_cost.max(1);
        // Header, divider, and at least one display line per body record.
        if lines_left < self.body.len() + 2 {
            return false;
        }
        lines_left -= 1; // divider
        for (_, cells) in self.records() {
            let lines = cells
                .iter()
                .zip(widths)
                .map(|(cell, &width)| {
                    if cell.width <= width {
                        return 1;
                    }
                    let width = if widths.len() == 1 {
                        width - continuation_marker(width - cell.widest).1
                    } else {
                        width
                    };
                    // A soft wrap can leave unused space, but two successive
                    // fragments consume at least one greedy line's worth of input
                    // (including discarded break spaces). Allow for wide clusters.
                    let fill = width.saturating_sub(cell.widest).max(1);
                    2 * cell.width.div_ceil(fill)
                })
                .max()
                .unwrap_or(1);
            let Some(left) = lines_left.checked_sub(lines) else {
                return false;
            };
            lines_left = left;
        }
        true
    }

    fn grid_record(
        &self,
        layout: &mut Layout<'_>,
        part: BlockPosition,
        cells: &[Cell],
        widths: &[usize],
    ) -> Vec<Row> {
        let texts: Vec<_> = cells.iter().map(|cell| Text::new(&cell.spans)).collect();
        let mut cursors = vec![0; texts.len()];
        let mut rows = Vec::new();
        loop {
            let continued = !rows.is_empty();
            let mut row = layout.grid_row(part);
            for (column, (&width, alignment)) in widths.iter().zip(&self.alignments).enumerate() {
                let mut width = width;
                let fragment = texts.get(column).and_then(|text| {
                    let cursor = &mut cursors[column];
                    if *cursor == text.clusters.len() {
                        return None;
                    }
                    if continued && widths.len() == 1 {
                        let (marker, marker_width) =
                            continuation_marker(width - cells[column].widest);
                        decorate(&mut row, marker, marker_width);
                        width -= marker_width;
                    }
                    Some((text, wrap(&text.clusters, cursor, width)))
                });
                let last = column + 1 == widths.len();
                if column > 0 {
                    spaces(&mut row, 1);
                    decorate(&mut row, if continued { "┊" } else { "│" }, 1);
                    if !last || fragment.is_some() {
                        spaces(&mut row, 1);
                    }
                }
                let available = width - fragment.as_ref().map_or(0, |(_, fragment)| fragment.width);
                let mut left = 0;
                if let Some((text, fragment)) = fragment {
                    left = match alignment {
                        Alignment::None | Alignment::Left => 0,
                        Alignment::Center => available / 2,
                        Alignment::Right => available,
                    };
                    spaces(&mut row, left);
                    append_fragment(&mut row, column, text, fragment, part);
                }
                if !last {
                    spaces(&mut row, available - left);
                }
            }
            rows.push(row);
            if texts
                .iter()
                .zip(&cursors)
                .all(|(text, &cursor)| cursor == text.clusters.len())
            {
                return rows;
            }
        }
    }
}

enum CompactLine {
    First,
    SameCell,
    NextCell,
}

struct Layout<'a> {
    initial: Option<(&'a str, usize)>,
    continuation: (&'a str, usize),
    max_prefix: usize,
    width: usize,
}

impl<'a> Layout<'a> {
    fn new(initial: &'a str, continuation: &'a str, width: usize) -> Self {
        let initial = (initial, display_width(initial));
        let continuation = (continuation, display_width(continuation));
        Self {
            initial: Some(initial),
            continuation,
            max_prefix: initial.1.max(continuation.1),
            width,
        }
    }

    fn prefix_width(&self) -> usize {
        self.max_prefix
    }

    fn grid_row(&mut self, part: BlockPosition) -> Row {
        let (prefix, width) = self.initial.take().unwrap_or(self.continuation);
        let mut row = Row::at(part);
        decorate(&mut row, prefix, width);
        spaces(&mut row, self.max_prefix - width);
        row
    }

    fn divider(&mut self, widths: &[usize]) -> Row {
        let mut row = self.grid_row(BlockPosition::TableHeader);
        for (index, &width) in widths.iter().enumerate() {
            if index != 0 {
                decorate(&mut row, "┼", 1);
            }
            let run = width + usize::from(index > 0) + usize::from(index + 1 < widths.len());
            decorate(&mut row, &"─".repeat(run), run);
        }
        row
    }

    fn compact_record(&mut self, part: BlockPosition, cells: &[Cell]) -> Vec<Row> {
        let mut rows = Vec::new();
        let mut row: Option<Row> = None;
        for (column, cell) in cells.iter().enumerate() {
            let text = Text::new(&cell.spans);
            let empty = text.clusters.is_empty();
            // Start the next cell on a fresh line rather than putting the
            // separator or a partial first word at the end of this one.
            let first_word = text
                .clusters
                .iter()
                .take_while(|cluster| cluster.space == BreakSpace::No)
                .map(|cluster| cluster.width)
                .sum::<usize>();
            let mut cursor = 0;
            loop {
                let next_width = text.clusters[cursor..]
                    .iter()
                    .find(|cluster| cluster.width > 0)
                    .map_or(1, |cluster| cluster.width);
                let mut line = if let Some(mut line) = row.take() {
                    if line.width + SEPARATOR_WIDTH + first_word.max(next_width) <= self.width {
                        decorate(&mut line, " │ ", SEPARATOR_WIDTH);
                        line
                    } else {
                        rows.push(line);
                        self.compact_row(part, next_width, CompactLine::NextCell)
                    }
                } else {
                    let kind = if rows.is_empty() {
                        CompactLine::First
                    } else {
                        CompactLine::SameCell
                    };
                    self.compact_row(part, next_width, kind)
                };
                if empty {
                    // Trailing empty cells are already omitted. Mark interior
                    // gaps explicitly so they survive a wrap at a cell boundary.
                    decorate(&mut line, "∅", 1);
                    line.locate(column, 0..0);
                } else {
                    let fragment = wrap(&text.clusters, &mut cursor, self.width - line.width);
                    append_fragment(&mut line, column, &text, fragment, part);
                }
                if cursor == text.clusters.len() {
                    row = Some(line);
                    break;
                }
                rows.push(line);
            }
        }
        rows.push(row.unwrap_or_else(|| self.compact_row(part, 1, CompactLine::First)));
        rows
    }

    fn compact_row(&mut self, part: BlockPosition, next_width: usize, kind: CompactLine) -> Row {
        let (prefix, width) = self.initial.take().unwrap_or(self.continuation);
        let mut row = Row::at(part);
        // Don't let a deep quote/list prefix turn a wide line into one cell
        // of content. Reserve about half the row, or more for a wide grapheme.
        let spare = self.width.saturating_sub(next_width.max(self.width / 2));
        let (marker, marker_width) = match kind {
            CompactLine::NextCell if spare >= 3 => ("┊│ ", 3),
            CompactLine::NextCell if spare == 2 => ("┊│", 2),
            CompactLine::SameCell | CompactLine::NextCell => continuation_marker(spare),
            CompactLine::First => ("", 0),
        };
        if width + marker_width <= spare {
            decorate(&mut row, prefix, width);
        }
        decorate(&mut row, marker, marker_width);
        row
    }
}

fn append_fragment(
    row: &mut Row,
    column: usize,
    text: &Text<'_>,
    fragment: Fragment,
    part: BlockPosition,
) {
    row.locate(
        column,
        text.offset(fragment.range.start)..text.offset(fragment.range.end),
    );
    row.width += fragment.width;
    text.append(fragment.range, row, part == BlockPosition::TableHeader);
}

fn continuation_marker(spare: usize) -> (&'static str, usize) {
    match spare {
        0 => ("", 0),
        1 => ("┊", 1),
        _ => ("┊ ", 2),
    }
}

fn decorate(row: &mut Row, text: &str, width: usize) {
    push_span(&mut row.spans, text, DIM);
    row.width += width;
}

fn spaces(row: &mut Row, count: usize) {
    if count > 0 {
        push_span(&mut row.spans, &" ".repeat(count), Style::default());
        row.width += count;
    }
}

struct Fragment {
    range: Range<usize>,
    width: usize,
}

fn wrap(text: &[Cluster], cursor: &mut usize, width: usize) -> Fragment {
    let start = *cursor;
    let mut end = start;
    let mut used: usize = 0;
    let mut boundary = None;
    let mut seen_word = false;
    while let Some(cluster) = text.get(end) {
        if cluster.space == BreakSpace::Discard
            && seen_word
            && text[end - 1].space != BreakSpace::Discard
        {
            boundary = Some((end, used));
        }
        if cluster.width > width.saturating_sub(used) && used != 0 {
            break;
        }
        seen_word |= cluster.space == BreakSpace::No;
        used += cluster.width;
        end += 1;
        if cluster.space == BreakSpace::Preserve
            && seen_word
            && text
                .get(end)
                .is_none_or(|next| next.space != BreakSpace::Preserve)
        {
            boundary = Some((end, used));
        }
    }
    *cursor = end;
    if end < text.len()
        && let Some((at, before_space)) = boundary
    {
        end = at;
        used = before_space;
        // Whitespace at a soft break is consumed, not printed. This includes
        // a space immediately after a completely full line.
        *cursor = at
            + text[at..]
                .iter()
                .take_while(|cluster| cluster.space == BreakSpace::Discard)
                .count();
    }
    Fragment {
        range: start..end,
        width: used,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn water_filling_respects_bounds_and_distributes_remainders() {
        let columns = [
            Column {
                minimum: 1,
                natural: 1,
                ..Column::default()
            },
            Column {
                minimum: 4,
                natural: 10,
                ..Column::default()
            },
            Column {
                minimum: 4,
                natural: 20,
                ..Column::default()
            },
            Column {
                minimum: 2,
                natural: 2,
                ..Column::default()
            },
        ];
        assert_eq!(allocate(&columns, 100), Some(vec![1, 10, 20, 2]));
        assert_eq!(allocate(&columns, 27), Some(vec![1, 10, 14, 2]));
        assert_eq!(allocate(&columns, 12), Some(vec![1, 5, 4, 2]));
        assert_eq!(allocate(&columns, 11), Some(vec![1, 4, 4, 2]));
        assert_eq!(allocate(&columns, 10), None);
    }

    fn wrap_spans(spans: &[Span], width: usize) -> Vec<Row> {
        let text = Text::new(spans);
        let mut cursor = 0;
        let mut rows = Vec::new();
        while cursor < text.clusters.len() {
            let mut row = Row::default();
            let fragment = wrap(&text.clusters, &mut cursor, width);
            text.append(fragment.range, &mut row, false);
            rows.push(row);
        }
        rows
    }

    fn plain(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|row| row.text().collect()).collect()
    }

    #[test]
    fn code_wraps_at_spaces_without_removing_them_and_hard_wraps_paths() {
        // Preserving whitespace is independent of whether the code is dim.
        let rows = wrap_spans(
            &[Span {
                text: "ab /a/long/path".into(),
                style: Style::default(),
                preserve_space: true,
            }],
            5,
        );
        assert_eq!(plain(&rows), ["ab ", "/a/lo", "ng/pa", "th"]);
        let rows = wrap_spans(
            &[Span {
                text: "ab /a/long/path".into(),
                style: DIM,
                preserve_space: false,
            }],
            5,
        );
        assert_eq!(plain(&rows), ["ab", "/a/lo", "ng/pa", "th"]);
    }

    #[test]
    fn wrapping_crosses_style_boundaries_but_keeps_code_spaces_and_combining_marks() {
        let mut spans = Vec::new();
        push_span(&mut spans, "a ", Style::default());
        push_span(
            &mut spans,
            "con",
            Style {
                bold: true,
                ..Style::default()
            },
        );
        push_span(&mut spans, "fig e\u{301}界 ", Style::default());
        push_run(&mut spans, "a  b", DIM, true);
        let wrapped = wrap_spans(&spans, 6);
        assert_eq!(plain(&wrapped), ["a", "config", "e\u{301}界", "a  b"]);
        assert_eq!(wrapped[1].spans[0].text, "con");
        assert!(wrapped[1].spans[0].style.bold);
        assert!(!wrapped[1].spans[1].style.bold);
        assert!(wrapped[3].spans[0].style.dim);

        let mut spans = Vec::new();
        push_span(&mut spans, "界\u{301}x", Style::default());
        assert_eq!(plain(&wrap_spans(&spans, 2)), ["界\u{301}", "x"]);
    }
}
