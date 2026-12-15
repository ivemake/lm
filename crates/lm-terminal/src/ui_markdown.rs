mod table;
mod text;

use std::io::{self, Write};

use crate::{ui_layout::sanitize, ui_text::display_width};
use crossterm::{
    queue,
    style::{Attribute, Color, SetAttribute, SetForegroundColor},
};
use pulldown_cmark::{
    Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd, TextMergeStream,
};

use self::{
    table::{Table, TableBuilder},
    text::Text,
};

/// A restrained green that remains legible beside successful tool cards.
/// Deeper heading levels step toward the success card's dark green background.
fn heading_color(level: u8) -> Color {
    let level = level.clamp(1, 6) - 1;
    Color::Rgb {
        r: 145 - 20 * level,
        g: 220 - 30 * level,
        b: 145 - 20 * level,
    }
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Style {
    bold: bool,
    italic: bool,
    underlined: bool,
    dim: bool,
    crossed_out: bool,
    heading_level: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Span {
    text: String,
    style: Style,
    preserve_space: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Line {
    content: Content,
    prefix: String,
    continuation: String,
}

#[derive(Clone, Debug)]
enum Content {
    Text(Vec<Span>),
    Table(Table),
}

impl Default for Content {
    fn default() -> Self {
        Self::Text(Vec::new())
    }
}

impl Line {
    pub(crate) fn plain(text: &str) -> Self {
        let mut line = Self::default();
        line.push(text, Style::default());
        line
    }

    pub(crate) fn labeled(label: &str, value: &str) -> Self {
        let mut line = Self::default();
        line.push(
            label,
            Style {
                dim: true,
                ..Style::default()
            },
        );
        line.push(" ", Style::default());
        line.push(value, Style::default());
        line
    }

    fn push(&mut self, text: impl AsRef<str>, style: Style) {
        let Content::Text(spans) = &mut self.content else {
            unreachable!("cannot append text to a table block");
        };
        push_span(spans, text.as_ref(), style);
    }

    fn is_empty(&self) -> bool {
        matches!(&self.content, Content::Text(spans) if spans.is_empty()) && self.prefix.is_empty()
    }
}

fn push_span(spans: &mut Vec<Span>, text: &str, style: Style) {
    push_run(spans, text, style, false);
}

fn push_run(spans: &mut Vec<Span>, text: &str, style: Style, preserve_space: bool) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.style == style
        && last.preserve_space == preserve_space
    {
        last.text.push_str(text);
    } else {
        spans.push(Span {
            text: text.to_owned(),
            style,
            preserve_space,
        });
    }
}

struct Document {
    lines: Vec<Line>,
}

impl Default for Document {
    fn default() -> Self {
        Self {
            lines: vec![Line::default()],
        }
    }
}

impl Document {
    fn current(&self) -> &Line {
        self.lines.last().expect("a document always has a line")
    }

    fn current_mut(&mut self) -> &mut Line {
        self.lines.last_mut().expect("a document always has a line")
    }

    fn push(&mut self, text: impl AsRef<str>, style: Style) {
        self.current_mut().push(text, style);
    }

    /// Finish the current line, unless it has already been finished.
    fn newline(&mut self) {
        if !self.current().is_empty() {
            self.lines.push(Line::default());
        }
    }

    /// Finish the current line even when it is empty. This preserves blank
    /// lines in code blocks and consecutive explicit breaks.
    fn hard_newline(&mut self) {
        self.lines.push(Line::default());
    }

    /// Leave exactly one empty display row before subsequent content.
    fn blank_line(&mut self) {
        if self.lines.len() == 1 && self.current().is_empty() {
            return;
        }
        self.newline();
        let previous_is_content = self
            .lines
            .get(self.lines.len().saturating_sub(2))
            .is_some_and(|line| !line.is_empty());
        if previous_is_content {
            self.lines.push(Line::default());
        }
    }

    fn finish(&mut self) {
        loop {
            while self.lines.last().is_some_and(Line::is_empty) {
                self.lines.pop();
            }
            let Some(line) = self.lines.last_mut() else {
                return;
            };
            let Content::Text(spans) = &mut line.content else {
                return;
            };
            while let Some(last) = spans.last_mut() {
                let length = last.text.trim_end().len();
                last.text.truncate(length);
                if last.text.is_empty() {
                    spans.pop();
                } else {
                    break;
                }
            }
            if spans.is_empty() {
                line.prefix.truncate(line.prefix.trim_end().len());
            }
            if line.is_empty() {
                self.lines.pop();
            } else {
                return;
            }
        }
    }
}

#[derive(Default)]
struct Styles {
    bold: usize,
    italic: usize,
    code: usize,
    links: Vec<Link>,
    heading_level: Option<u8>,
    crossed_out: usize,
    images: Vec<Image>,
}

impl Styles {
    fn current(&self) -> Style {
        Style {
            bold: self.bold > 0 || self.heading_level.is_some(),
            italic: self.italic > 0,
            underlined: !self.links.is_empty(),
            dim: self.code > 0,
            crossed_out: self.crossed_out > 0,
            heading_level: self.heading_level,
        }
    }
}

struct Link {
    destination: String,
    show_destination: bool,
}

struct Image {
    destination: String,
    has_alt_text: bool,
}

#[derive(Clone)]
struct List {
    ordered: bool,
    next: u64,
    marker_width: Option<usize>,
}

impl List {
    fn next_marker(&mut self) -> String {
        let marker = if self.ordered {
            let marker = format!("{}. ", self.next);
            self.next += 1;
            marker
        } else {
            "• ".to_owned()
        };
        self.marker_width = Some(display_width(&marker));
        marker
    }
}

/// Parse and write CommonMark plus tables using crossterm style commands.
/// Model-provided controls are removed before parsing, and terminal state is
/// reset after the document so styling cannot leak into subsequent output.
pub(crate) fn write(writer: &mut impl Write, markdown: &str, width: usize) -> io::Result<()> {
    for row in rows(&parse_lines(markdown), width) {
        row.write(writer, usize::MAX)?;
        writeln!(writer)?;
    }
    Ok(())
}

pub(crate) fn parse_lines(markdown: &str) -> Vec<Line> {
    parse(markdown).lines
}

pub(crate) fn rows(lines: &[Line], width: usize) -> impl Iterator<Item = Row> {
    // Leave the final column unused to avoid terminal autowrap.
    let width = width.saturating_sub(1).max(1);
    lines.iter().enumerate().flat_map(move |(block, line)| {
        let (text, table) = match &line.content {
            Content::Text(spans) => (Some(wrap_line(line, spans, width)), None),
            Content::Table(table) => (
                None,
                Some(table.rows(&line.prefix, &line.continuation, width)),
            ),
        };
        text.into_iter()
            .flatten()
            .chain(table.into_iter().flatten())
            .map(move |mut row| {
                row.position.block = block;
                row
            })
    })
}

/// Coordinates in the parsed document, not in the rendered table or viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Position {
    block: usize,
    part: BlockPosition,
    cell: Option<(usize, usize)>, // Column and byte offset inside the cell.
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockPosition {
    Text(usize), // Byte offset in the visible text of this block.
    TableHeader,
    TableBody(usize),
}

impl Default for BlockPosition {
    fn default() -> Self {
        Self::Text(0)
    }
}

impl Position {
    pub(crate) fn resolve<'a>(self, rows: impl Iterator<Item = &'a Row>) -> usize {
        let mut record_start = None;
        let mut nearest = None;
        for (index, row) in rows.enumerate() {
            if row.position.block < self.block {
                continue;
            }
            if row.position.block > self.block {
                return nearest.or(record_start).unwrap_or(index);
            }
            if let (BlockPosition::Text(target), BlockPosition::Text(start)) =
                (self.part, row.position.part)
            {
                if start > target {
                    return nearest.unwrap_or(index);
                }
                nearest = Some(index);
            } else if row.position.part == self.part {
                record_start.get_or_insert(index);
                let Some((column, byte)) = self.cell else {
                    return index;
                };
                for fragment in row
                    .fragments
                    .iter()
                    .filter(|fragment| fragment.column == column)
                {
                    // A soft break may have swallowed the anchored whitespace.
                    // Prefer the next fragment of that cell if it still exists.
                    if byte == fragment.bytes.start || byte < fragment.bytes.end {
                        return index;
                    }
                    nearest = Some(index);
                }
            } else if record_start.is_some() {
                break;
            }
        }
        nearest.or(record_start).unwrap_or(0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CellFragment {
    column: usize,
    bytes: std::ops::Range<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Row {
    spans: Vec<Span>,
    position: Position,
    fragments: Vec<CellFragment>,
    width: usize,
}

impl Row {
    fn at(part: BlockPosition) -> Self {
        Self {
            position: Position {
                part,
                ..Position::default()
            },
            ..Self::default()
        }
    }

    fn locate(&mut self, column: usize, bytes: std::ops::Range<usize>) {
        if !bytes.is_empty() {
            self.position.cell.get_or_insert((column, bytes.start));
        }
        self.fragments.push(CellFragment { column, bytes });
    }

    #[cfg(test)]
    pub(crate) fn text(&self) -> impl Iterator<Item = &str> {
        self.spans.iter().map(|span| span.text.as_str())
    }

    pub(crate) fn position(&self) -> Position {
        // A compact line with only an empty-cell marker has no byte offset,
        // but can still be anchored to that column.
        Position {
            cell: self
                .position
                .cell
                .or_else(|| self.fragments.first().map(|fragment| (fragment.column, 0))),
            ..self.position
        }
    }

    pub(crate) fn write(&self, out: &mut impl Write, width: usize) -> io::Result<()> {
        let mut remaining = if width >= self.width {
            usize::MAX
        } else {
            let visible = text::visible(&self.spans);
            text::fitting_bytes(&visible, width)
        };
        for span in &self.spans {
            if remaining == 0 {
                break;
            }
            let bytes = remaining.min(span.text.len());
            apply_style(out, span.style)?;
            out.write_all(&span.text.as_bytes()[..bytes])?;
            remaining -= bytes;
        }
        queue!(out, SetAttribute(Attribute::Reset))
    }
}

fn apply_style(writer: &mut impl Write, style: Style) -> io::Result<()> {
    queue!(writer, SetAttribute(Attribute::Reset))?;
    if let Some(level) = style.heading_level {
        queue!(writer, SetForegroundColor(heading_color(level)))?;
    }
    if style.bold {
        queue!(writer, SetAttribute(Attribute::Bold))?;
    }
    if style.italic {
        queue!(writer, SetAttribute(Attribute::Italic))?;
    }
    if style.underlined {
        queue!(writer, SetAttribute(Attribute::Underlined))?;
    }
    if style.dim {
        queue!(writer, SetAttribute(Attribute::Dim))?;
    }
    if style.crossed_out {
        queue!(writer, SetAttribute(Attribute::CrossedOut))?;
    }
    Ok(())
}

fn wrap_line(line: &Line, spans: &[Span], width: usize) -> Vec<Row> {
    let initial = (&line.prefix, display_width(&line.prefix));
    let continuation = (&line.continuation, display_width(&line.continuation));
    let text = Text::new(spans);
    let mut rows = Vec::new();
    let mut start = 0;
    loop {
        let (prefix, prefix_width) = if rows.is_empty() {
            initial
        } else {
            continuation
        };
        let next_width = text.clusters.get(start).map_or(0, |cluster| cluster.width);
        let mut row = Row::at(BlockPosition::Text(text.offset(start)));
        let mut remaining = width;
        // Drop decoration if it would keep the next cluster off the row.
        if prefix_width + next_width <= width {
            push_span(
                &mut row.spans,
                prefix,
                Style {
                    dim: true,
                    ..Style::default()
                },
            );
            row.width += prefix_width;
            remaining -= prefix_width;
        }
        let mut end = start;
        while let Some(cluster) = text.clusters.get(end) {
            if cluster.width > remaining && end != start {
                break;
            }
            remaining = remaining.saturating_sub(cluster.width);
            row.width += cluster.width;
            end += 1;
        }
        text.append(start..end, &mut row, false);
        rows.push(row);
        if end == text.clusters.len() {
            return rows;
        }
        start = end;
    }
}

fn parse(markdown: &str) -> Document {
    let source = sanitize(markdown);
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut renderer = Renderer::default();
    // A decoded control sequence can span adjacent text events.
    for event in TextMergeStream::new(Parser::new_ext(&source, options)) {
        renderer.event(event);
    }
    renderer.finish()
}

#[derive(Default)]
struct Renderer {
    document: Document,
    quote_depth: usize,
    lists: Vec<List>,
    pending_item_marker: Option<String>,
    styles: Styles,
    table: Option<TableBuilder>,
}

impl Renderer {
    fn newline(&mut self) {
        self.document.newline();
    }

    fn hard_newline(&mut self) {
        self.document.hard_newline();
    }

    fn blank_line(&mut self) {
        self.document.blank_line();
    }

    fn line_prefix(&mut self) {
        if !self.document.current().is_empty() {
            return;
        }

        let mut initial = "│ ".repeat(self.quote_depth);
        let mut continuation = initial.clone();

        let pending_level = self
            .pending_item_marker
            .as_ref()
            .map(|_| self.lists.len() - 1);
        for (level, list) in self.lists.iter().enumerate() {
            let width = list.marker_width.unwrap_or(0);
            if pending_level == Some(level) {
                let marker = self
                    .pending_item_marker
                    .as_deref()
                    .expect("pending level has a marker");
                initial.push_str(marker);
                continuation.extend(std::iter::repeat_n(' ', display_width(marker)));
            } else {
                initial.extend(std::iter::repeat_n(' ', width));
                continuation.extend(std::iter::repeat_n(' ', width));
            }
        }
        self.pending_item_marker = None;
        let line = self.document.current_mut();
        line.prefix = initial;
        line.continuation = continuation;
    }

    fn push_text(&mut self, text: &str, style: Style) {
        if let Some(table) = &mut self.table {
            table.push(text, style, self.styles.code > 0);
        } else {
            self.line_prefix();
            self.document.push(text, style);
        }
    }

    fn text(&mut self, text: &str) {
        // Markdown entities can introduce controls after the source was cleaned.
        let text = sanitize(text);
        if !text.is_empty() {
            for image in &mut self.styles.images {
                image.has_alt_text = true;
            }
        }
        let style = self.styles.current();
        if self.table.is_some() {
            for (index, part) in text.split('\n').enumerate() {
                if index > 0 {
                    self.push_text(" ", style);
                }
                self.push_text(part, style);
            }
            return;
        }
        for (index, part) in text.split('\n').enumerate() {
            if index > 0 {
                self.hard_newline();
            }
            if !part.is_empty() {
                self.push_text(part, style);
            }
        }
    }

    fn start_item(&mut self) {
        self.newline();
        let marker = self
            .lists
            .last_mut()
            .expect("pulldown-cmark nests items inside lists")
            .next_marker();
        self.pending_item_marker = Some(marker);
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => self.text(&text),
            Event::Code(code) => {
                self.styles.code += 1;
                self.text(&code);
                self.styles.code -= 1;
            }
            Event::SoftBreak | Event::HardBreak => {
                if self.table.is_some() {
                    self.push_text(" ", self.styles.current());
                } else {
                    self.hard_newline();
                }
            }
            Event::Rule => {
                self.blank_line();
                self.text("—");
                self.blank_line();
            }
            Event::TaskListMarker(done) => self.text(if done { "[x] " } else { "[ ] " }),
            // Inline HTML tags are omitted while their textual children remain.
            Event::InlineHtml(_) => {}
            // A block arrives as one event, including its contents. Preserve it
            // as dimmed source rather than silently discarding assistant text.
            Event::Html(html) => {
                self.styles.code += 1;
                self.text(&html);
                self.styles.code -= 1;
            }
            Event::FootnoteReference(reference) => self.text(&format!("[{reference}]")),
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                if self.pending_item_marker.is_none() {
                    self.blank_line();
                }
            }
            Tag::Heading { level, .. } => {
                self.blank_line();
                self.styles.heading_level = Some(heading_level(level));
            }
            Tag::BlockQuote(_) => {
                self.blank_line();
                self.quote_depth += 1;
            }
            Tag::List(start) => {
                if self.pending_item_marker.is_some() {
                    self.line_prefix();
                }
                self.newline();
                self.lists.push(List {
                    ordered: start.is_some(),
                    next: start.unwrap_or(1),
                    marker_width: None,
                });
            }
            Tag::Item => self.start_item(),
            Tag::Emphasis => self.styles.italic += 1,
            Tag::Strong => self.styles.bold += 1,
            Tag::Strikethrough => self.styles.crossed_out += 1,
            Tag::CodeBlock(_) => {
                self.blank_line();
                self.styles.code += 1;
            }
            Tag::Link {
                link_type,
                dest_url,
                ..
            } => self.styles.links.push(Link {
                destination: dest_url.into_string(),
                show_destination: !matches!(link_type, LinkType::Autolink | LinkType::Email),
            }),
            Tag::Image { dest_url, .. } => self.styles.images.push(Image {
                destination: dest_url.into_string(),
                has_alt_text: false,
            }),
            Tag::Table(alignments) => self.table = Some(TableBuilder::new(alignments)),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.blank_line(),
            TagEnd::Heading(_) => {
                self.styles.heading_level = None;
                self.blank_line();
            }
            TagEnd::BlockQuote(_) => {
                self.quote_depth = self.quote_depth.saturating_sub(1);
                self.blank_line();
            }
            TagEnd::List(_) => {
                self.lists.pop();
                self.newline();
            }
            TagEnd::Item => {
                if self.pending_item_marker.is_some() {
                    self.line_prefix();
                }
                self.pending_item_marker = None;
                if let Some(list) = self.lists.last_mut() {
                    list.marker_width = None;
                }
                self.newline();
            }
            TagEnd::Emphasis => self.styles.italic = self.styles.italic.saturating_sub(1),
            TagEnd::Strong => self.styles.bold = self.styles.bold.saturating_sub(1),
            TagEnd::Strikethrough => {
                self.styles.crossed_out = self.styles.crossed_out.saturating_sub(1);
            }
            TagEnd::CodeBlock => {
                self.styles.code = self.styles.code.saturating_sub(1);
                self.blank_line();
            }
            TagEnd::Link => {
                if let Some(link) = self.styles.links.pop()
                    && link.show_destination
                    && !link.destination.is_empty()
                {
                    self.text(&format!(" ({})", link.destination));
                }
            }
            TagEnd::Image => {
                if let Some(image) = self.styles.images.pop() {
                    if image.has_alt_text {
                        self.text(&format!(" (image: {})", image.destination));
                    } else {
                        self.text(&format!("[image: {}]", image.destination));
                    }
                }
            }
            TagEnd::TableCell => {
                if let Some(table) = &mut self.table {
                    table.finish_cell();
                }
            }
            TagEnd::TableHead => {
                if let Some(table) = &mut self.table {
                    table.finish_header();
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = &mut self.table {
                    table.finish_row();
                }
            }
            TagEnd::Table => self.finish_table(),
            _ => {}
        }
    }

    fn finish_table(&mut self) {
        let Some(table) = self.table.take() else {
            return;
        };
        self.blank_line();
        self.line_prefix();
        self.document.current_mut().content = Content::Table(table.finish());
        self.blank_line();
    }

    fn finish(mut self) -> Document {
        self.document.finish();
        self.document
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(markdown: &str, width: usize) -> (String, String) {
        let mut rendered = Vec::new();
        write(&mut rendered, markdown, width).unwrap();
        let rendered = String::from_utf8(rendered).unwrap();
        let plain = sanitize(&rendered);
        (rendered, plain)
    }

    #[test]
    fn decoded_controls_are_cleaned_before_wrapping() {
        let mut actual = Vec::new();
        let mut expected = Vec::new();
        write(&mut actual, "**x&Tab;y&#7;z&#13;&#10;end**", 6).unwrap();
        write(&mut expected, "**x    yz\nend**", 6).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn parsing_preserves_semantic_styles() {
        let document = parse("# Title\n\n**bold** *italic* `code` [link](https://example.test)");
        let spans = document
            .lines
            .iter()
            .flat_map(|line| match &line.content {
                Content::Text(spans) => spans.as_slice(),
                Content::Table(_) => &[],
            })
            .collect::<Vec<_>>();

        assert!(spans.iter().any(|span| {
            span.text == "Title" && span.style.heading_level == Some(1) && span.style.bold
        }));
        assert!(
            spans
                .iter()
                .any(|span| span.text == "bold" && span.style.bold)
        );
        assert!(
            spans
                .iter()
                .any(|span| span.text == "italic" && span.style.italic)
        );
        assert!(
            spans
                .iter()
                .any(|span| span.text == "code" && span.style.dim)
        );
        assert!(
            spans
                .iter()
                .any(|span| span.text == "link" && span.style.underlined)
        );
    }

    #[test]
    fn heading_green_dims_with_each_level() {
        let colors = (1..=6).map(heading_color).collect::<Vec<_>>();
        assert_eq!(
            colors[0],
            Color::Rgb {
                r: 145,
                g: 220,
                b: 145
            }
        );
        for pair in colors.windows(2) {
            let (
                Color::Rgb {
                    r: r1,
                    g: g1,
                    b: b1,
                },
                Color::Rgb {
                    r: r2,
                    g: g2,
                    b: b2,
                },
            ) = (pair[0], pair[1])
            else {
                unreachable!("heading colors are RGB")
            };
            assert!(r2 < r1 && g2 < g1 && b2 < b1);
        }
    }

    #[test]
    fn renders_nested_and_loose_lists() {
        let (_, nested) = render("- outer\n  - inner\n- next", 80);
        assert_eq!(nested, "• outer\n  • inner\n• next\n");

        let (_, loose) = render("- first\n\n  second paragraph\n\n- next", 80);
        assert_eq!(loose, "• first\n\n  second paragraph\n\n• next\n");
    }

    #[test]
    fn renders_header_only_and_styled_tables() {
        let (rendered, plain) = render("| *a* | `b` |\n|---|---|", 80);
        assert_eq!(plain, "a │ b\n──┼──\n");
        assert!(rendered.contains("\x1b[3m"));
        assert!(rendered.contains("\x1b[2m"));
    }

    const COMMANDS: &str = "\
| Command | Description | Status | Duration |
| --- | --- | --- | ---: |
| read | Read files from the workspace | OK | 12ms |
| write | Create or update files | OK | 34ms |
| bash | Execute commands inside an isolated environment | OK | 142ms |";

    #[test]
    fn table_uses_natural_width_then_wraps_the_long_column() {
        assert_eq!(
            render(COMMANDS, 120).1,
            "\
Command │ Description                                     │ Status │ Duration
────────┼─────────────────────────────────────────────────┼────────┼─────────
read    │ Read files from the workspace                   │ OK     │     12ms
write   │ Create or update files                          │ OK     │     34ms
bash    │ Execute commands inside an isolated environment │ OK     │    142ms
"
        );
        assert_eq!(
            render(COMMANDS, 60).1,
            "\
Command │ Description                   │ Status │ Duration
────────┼───────────────────────────────┼────────┼─────────
read    │ Read files from the workspace │ OK     │     12ms
write   │ Create or update files        │ OK     │     34ms
bash    │ Execute commands inside an    │ OK     │    142ms
        ┊ isolated environment          ┊        ┊
"
        );
        assert_eq!(
            render(COMMANDS, 40).1,
            "\
Command │ Descripti │ Status │ Duration
        ┊ on        ┊        ┊
────────┼───────────┼────────┼─────────
read    │ Read      │ OK     │     12ms
        ┊ files     ┊        ┊
        ┊ from the  ┊        ┊
        ┊ workspace ┊        ┊
write   │ Create or │ OK     │     34ms
        ┊ update    ┊        ┊
        ┊ files     ┊        ┊
bash    │ Execute   │ OK     │    142ms
        ┊ commands  ┊        ┊
        ┊ inside an ┊        ┊
        ┊ isolated  ┊        ┊
        ┊ environme ┊        ┊
        ┊ nt        ┊        ┊
"
        );
    }

    #[test]
    fn compact_table_wraps_once_without_repeating_headers() {
        let markdown = "| *Name* | Long description | |\n| --- | --- | --- |\n| aa | Read **many** files | \n| bb | Go | yes |";
        let document = parse_lines(markdown);
        let compact: Vec<_> = rows(&document, 14).collect();
        let plain: Vec<_> = compact
            .iter()
            .map(|row| row.text().collect::<String>())
            .collect();
        assert_eq!(
            plain,
            [
                "Name │ Long",
                "┊ description",
                "aa │ Read",
                "┊ many files",
                "bb │ Go │ yes"
            ]
        );
        assert!(
            compact[0]
                .spans
                .iter()
                .any(|span| span.text == "Name" && span.style.bold && span.style.italic)
        );
        assert!(
            compact[3]
                .spans
                .iter()
                .any(|span| span.text == "many" && span.style.bold)
        );
        assert!(render(COMMANDS, 26).1.contains('┼'));
        assert!(!render(COMMANDS, 25).1.contains('┼'));
    }

    #[test]
    fn compact_wrap_keeps_separators_attached_to_cells() {
        let document = parse_lines(
            "| Name | Details | Status |\n|---|---|---|\n| read | Read configuration | completed-test |",
        );
        let compact: Vec<_> = rows(&document, 16).collect();
        assert_eq!(
            compact
                .iter()
                .map(|row| row.text().collect::<String>())
                .collect::<Vec<_>>(),
            [
                "Name │ Details",
                "┊│ Status",
                "read │ Read",
                "┊ configuration",
                "┊│ completed-te",
                "┊ st"
            ]
        );
        assert!(compact.iter().all(|row| row.position().cell.is_some()));

        let sparse = "|A|B|C|\n|-|-|-|\n|a||c|";
        assert!(render(sparse, 4).1.ends_with("a\n┊│∅\n┊│c\n"));
    }

    #[test]
    fn compact_wrap_limits_repeated_quote_decoration() {
        let quote = "> ".repeat(38);
        let markdown = format!(
            "{quote}| A | B |\n{quote}| - | - |\n{quote}| {} | OK |",
            "x".repeat(5_000)
        );
        let (rendered, plain) = render(&markdown, 80);
        assert_eq!(plain.matches('x').count(), 5_000);
        assert!(plain.lines().count() < 100);
        assert!(rendered.len() < 2 * markdown.len());
    }

    #[test]
    fn wrapped_grid_record_is_distinguishable_from_two_records() {
        let wrapped = "|A|B|\n|-|-|\n|123456|789012|";
        let separate = "|A|B|\n|-|-|\n|1234|7890|\n|56|12|";
        assert!(render(wrapped, 12).1.ends_with("1234 │ 7890\n56   ┊ 12\n"));
        assert!(render(separate, 12).1.ends_with("1234 │ 7890\n56   │ 12\n"));
        assert!(
            render("|A|\n|-|\n|123456|\n|7890|", 5)
                .1
                .ends_with("1234\n┊ 56\n7890\n")
        );
    }

    #[test]
    fn grid_aligns_each_wrapped_cell_and_preserves_styles() {
        let document = parse_lines(
            "| *Wide* head | `Center` | Right |\n| :--- | :---: | ---: |\n| 界界界 | **abcdefgh** | ~~xy~~ z |\n| short | | | ",
        );
        let grid: Vec<_> = rows(&document, 22).collect();
        let plain: Vec<_> = grid
            .iter()
            .map(|row| row.text().collect::<String>())
            .collect();
        assert_eq!(
            plain,
            [
                "Wide  │ Cente │ Right",
                "head  ┊   r   ┊",
                "──────┼───────┼──────",
                "界界  │ abcde │  xy z",
                "界    ┊  fgh  ┊",
                "short │       │",
            ]
        );
        assert!(
            grid[0]
                .spans
                .iter()
                .any(|span| span.text == "Wide" && span.style.bold && span.style.italic)
        );
        assert!(
            grid[0]
                .spans
                .iter()
                .any(|span| span.text == "Cente" && span.style.bold && span.style.dim)
        );
        assert!(
            grid[0]
                .spans
                .iter()
                .any(|span| span.text == "│" && span.style.dim && !span.style.bold)
        );
        assert!(
            grid[3]
                .spans
                .iter()
                .any(|span| span.text == "xy" && span.style.crossed_out && !span.style.dim)
        );
        assert!(
            grid[4]
                .spans
                .iter()
                .any(|span| span.text == "fgh" && span.style.bold)
        );
    }

    #[test]
    fn table_preserves_block_spacing_and_nested_prefixes() {
        let markdown =
            "before\n\n> 7. | Name | Value |\n>    | --- | --- |\n>    | item | here |\n\nafter";
        assert_eq!(
            render(markdown, 40).1,
            "before\n\n│ 7. Name │ Value\n│    ─────┼──────\n│    item │ here\n\nafter\n"
        );
        assert_eq!(
            render(markdown, 16).1,
            "before\n\n│ 7. Name\n│    ┊│ Value\n│    item\n│    ┊│ here\n\nafter\n"
        );
        assert_eq!(
            render("| Field |\n| --- |\n| &Tab;x&#7;y |", 80).1,
            "Field\n──────\n    xy\n"
        );
    }

    #[test]
    fn table_reflow_stays_within_width() {
        let document = parse_lines(
            "| Key | Path | Note |\n| --- | --- | --- |\n| 界 | `/tmp/long_filename` | e&#769; ## |\n| a | <https://example.test/long> | [link](https://test) |",
        );
        let wide: Vec<_> = rows(&document, 120).collect();
        assert!(
            wide.iter()
                .flat_map(|row| row.text())
                .any(|span| span == "link")
        );
        for width in 3..120 {
            let rendered: Vec<_> = rows(&document, width).collect();
            for row in rendered {
                let text: String = row.text().collect();
                assert!(
                    unicode_width::UnicodeWidthStr::width(text.as_str()) < width,
                    "width {width}: {text:?}"
                );
            }
        }
        assert_eq!(rows(&document, 120).collect::<Vec<_>>(), wide);
        let narrow = render("| 界 | A |\n| - | - |\n| 界 | B |", 1).1;
        assert!(narrow.contains("界\n"), "{narrow:?}");
    }

    #[test]
    fn compact_tables_preserve_interior_empty_cells_and_scale_linearly() {
        fn compact_fixture(size: usize) -> (usize, usize) {
            let markdown = format!(
                "| {} | Other | Last |\n| - | - | - |\n{}first | | end\n",
                "X".repeat(4 * size),
                "value\n".repeat(size),
            );
            let (_, plain) = render(&markdown, 18);
            let lines = plain.lines().count();
            assert_eq!(plain.lines().filter(|line| *line == "value").count(), size);
            assert!(plain.ends_with("first │ ∅ │ end\n"), "{plain}");
            assert_eq!(plain.matches('X').count(), 4 * size);
            assert!(plain.len() < 2 * markdown.len());
            assert!(lines <= 2 * size);
            (plain.len(), lines)
        }
        let small = compact_fixture(100);
        let large = compact_fixture(200);
        assert!(large.0 <= 2 * small.0);
        assert!(large.1 <= 2 * small.1);
    }

    #[test]
    fn compact_tables_omit_trailing_empty_cells() {
        let markdown = format!(
            "| Key |{}\n|{}\n{}",
            " |".repeat(19),
            " - |".repeat(20),
            "value\n".repeat(100)
        );
        let (_, plain) = render(&markdown, 18);
        assert_eq!(plain, format!("Key\n{}", "value\n".repeat(100)));
    }

    #[test]
    fn sparse_tables_bound_grid_expansion_even_when_the_grid_fits() {
        let markdown = |count: usize| {
            format!(
                "{}|\n{}|\n{}",
                "|x".repeat(30),
                "|-".repeat(30),
                "a\n".repeat(count)
            )
        };
        for width in [117, 118, 120, 200] {
            let small = render(&markdown(4_000), width).0;
            let (large, plain) = render(&markdown(8_000), width);
            assert_eq!(plain.lines().filter(|line| *line == "a").count(), 8_000);
            assert!(
                large.len() < 100_000,
                "width {width}: {} bytes",
                large.len()
            );
            assert!(large.len() <= 2 * small.len());
        }
        let dense = format!("|A|B|C|\n|-|-|-|\n{}", "|alpha|beta|gamma|\n".repeat(8_000));
        assert!(render(&dense, 80).1.contains('┼'));
    }

    #[test]
    fn table_writer_propagates_broken_pipe() {
        struct HeaderOnly(Vec<u8>);
        impl Write for HeaderOnly {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.0.contains(&b'\n') {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                self.0.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut writer = HeaderOnly(Vec::new());
        let markdown = "|A|B|\n|-|-|\n|alpha|beta|";
        assert_eq!(
            write(&mut writer, markdown, 80).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(
            sanitize(&String::from_utf8(writer.0).unwrap()),
            "A     │ B\n"
        );
    }

    #[test]
    fn inline_code_keeps_its_break_space_in_a_table_cell() {
        for (cell, first_row) in [("`ab /a/long/path`", "ab "), ("ab /a/long/path", "ab")] {
            let (_, plain) = render(&format!("| A |\n| - |\n| {cell} |"), 6);
            assert_eq!(plain.lines().nth(2), Some(first_row));
        }
    }

    #[test]
    fn emoji_align_and_fit_when_written_at_the_layout_width() {
        use unicode_width::UnicodeWidthStr;

        let document = parse_lines(
            "| Status | Name |\n| --- | --- |\n| ⚠️ | error |\n| 👩‍💻 | admin |\n| 👍🏽 | hello |",
        );
        let rendered: Vec<_> = rows(&document, 15).collect();
        assert_eq!(rendered.len(), 5);
        for (index, row) in rendered.iter().enumerate() {
            let text: String = row.text().collect();
            let separator = if index == 1 { '┼' } else { '│' };
            assert_eq!(text.split_once(separator).unwrap().0.width(), 7);
            let mut out = Vec::new();
            row.write(&mut out, 14).unwrap();
            assert_eq!(sanitize(&String::from_utf8(out).unwrap()), text);
        }
        let (_, narrow) = render("| Status |\n| - |\n| 👩‍💻 |", 1);
        assert!(narrow.lines().any(|line| line == "👩‍💻"));
    }

    #[test]
    fn grapheme_wrapping_and_clipping_cross_style_boundaries() {
        let mut line = Line::default();
        let bold = Style {
            bold: true,
            ..Style::default()
        };
        line.push("👩", bold);
        line.push("‍💻x", Style::default());
        let rendered: Vec<_> = rows(&[line], 3).collect();
        assert_eq!(rendered.len(), 2);
        assert_eq!(rendered[0].text().collect::<String>(), "👩‍💻");
        assert_eq!(rendered[0].spans[0].style, bold);
        assert_eq!(rendered[1].text().collect::<String>(), "x");
        for (width, expected) in [(1, ""), (2, "👩‍💻")] {
            let mut out = Vec::new();
            rendered[0].write(&mut out, width).unwrap();
            assert_eq!(sanitize(&String::from_utf8(out).unwrap()), expected);
        }
    }

    #[test]
    fn preserves_html_block_content() {
        let (_, plain) = render("<div>\nimportant\n</div>\n\nafter", 80);
        assert_eq!(plain, "<div>\nimportant\n</div>\n\nafter\n");
    }

    #[test]
    fn renders_links_and_images_without_concatenation_or_duplication() {
        let (_, plain) = render(
            "<https://example.com> [label](https://example.test) ![alt](image.png)",
            120,
        );
        assert_eq!(
            plain,
            "https://example.com label (https://example.test) alt (image: image.png)\n"
        );
    }

    #[test]
    fn wrapping_repeats_structural_prefixes_and_respects_wide_characters() {
        let (_, plain) = render("> - ab界cd", 9);
        assert_eq!(plain, "│ • ab界\n│   cd\n");
    }

    #[test]
    fn narrow_rows_drop_prefixes_that_would_hide_text() {
        let (_, plain) = render("> > > > > > Read this", 12);
        assert_eq!(plain, "Read this\n");

        let (_, plain) = render("> > a界", 6);
        assert_eq!(plain, "│ │ a\n界\n");
    }

    #[test]
    fn writes_the_documented_constructs_with_crossterm() {
        let (rendered, plain) = render(
            "> quote\n\n- **bold** with `code`\n\n| a | b |\n|---|---|\n| 1 | 2 |\n",
            80,
        );

        assert!(plain.contains("│ quote"));
        assert!(plain.contains("• bold with code"));
        assert!(plain.contains("a │ b"));
        assert!(rendered.contains('\x1b'));
    }
}
