use std::io::{self, Write};

use crate::{
    ui_layout::sanitize,
    ui_text::{character_width, clip_to_width, display_width},
};
use crossterm::{
    queue,
    style::{Attribute, Color, SetAttribute, SetForegroundColor},
};
use pulldown_cmark::{
    Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd, TextMergeStream,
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
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Line {
    spans: Vec<Span>,
    prefix: String,
    continuation: String,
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
        push_span(&mut self.spans, text.as_ref(), style);
    }

    fn is_empty(&self) -> bool {
        self.spans.is_empty() && self.prefix.is_empty()
    }
}

fn push_span(spans: &mut Vec<Span>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.text.push_str(text);
    } else {
        spans.push(Span {
            text: text.to_owned(),
            style,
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
            while let Some(last) = line.spans.last_mut() {
                let length = last.text.trim_end().len();
                last.text.truncate(length);
                if last.text.is_empty() {
                    line.spans.pop();
                } else {
                    break;
                }
            }
            if line.spans.is_empty() {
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

#[derive(Default)]
struct Table {
    rows: Vec<Vec<Vec<Span>>>,
    row: Vec<Vec<Span>>,
    cell: Vec<Span>,
}

impl Table {
    fn push(&mut self, text: &str, style: Style) {
        push_span(&mut self.cell, text, style);
    }

    fn finish_cell(&mut self) {
        self.row.push(std::mem::take(&mut self.cell));
    }

    fn finish_row(&mut self) {
        if !self.row.is_empty() {
            self.rows.push(std::mem::take(&mut self.row));
        }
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
    lines.iter().flat_map(move |line| wrap_line(line, width))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Row {
    spans: Vec<Span>,
    /// Excludes structural prefixes, which repeat when a line wraps.
    content_len: usize,
}

impl Row {
    #[cfg(test)]
    pub(crate) fn text(&self) -> impl Iterator<Item = &str> {
        self.spans.iter().map(|span| span.text.as_str())
    }

    pub(crate) fn content_len(&self) -> usize {
        self.content_len
    }

    pub(crate) fn write(&self, out: &mut impl Write, mut remaining: usize) -> io::Result<()> {
        for span in &self.spans {
            apply_style(out, span.style)?;
            let text = clip_to_width(&span.text, &mut remaining);
            out.write_all(text.as_bytes())?;
            if text.len() < span.text.len() {
                break;
            }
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

fn wrap_line(line: &Line, width: usize) -> Vec<Row> {
    let initial = (&line.prefix, display_width(&line.prefix));
    let continuation = (&line.continuation, display_width(&line.continuation));
    let mut characters = line
        .spans
        .iter()
        .flat_map(|span| span.text.chars().map(|ch| (ch, span.style)))
        .peekable();
    let mut rows = Vec::new();
    loop {
        let (prefix, prefix_width) = if rows.is_empty() {
            initial
        } else {
            continuation
        };
        let next_width = characters.peek().map_or(0, |&(ch, _)| character_width(ch));
        let mut row = Row::default();
        let mut remaining = width;
        // Drop decoration if it would keep the next character off the row.
        if prefix_width + next_width <= width {
            push_span(
                &mut row.spans,
                prefix,
                Style {
                    dim: true,
                    ..Style::default()
                },
            );
            remaining -= prefix_width;
        }
        while let Some(&(ch, style)) = characters.peek() {
            let cells = character_width(ch);
            if cells > remaining && row.content_len != 0 {
                break;
            }
            characters.next();
            push_span(&mut row.spans, ch.encode_utf8(&mut [0; 4]), style);
            row.content_len += 1;
            remaining = remaining.saturating_sub(cells);
        }
        rows.push(row);
        if characters.peek().is_none() {
            return rows;
        }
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
    table: Option<Table>,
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
            table.push(text, style);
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
            Tag::Table(_) => self.table = Some(Table::default()),
            Tag::TableCell => {
                if let Some(table) = &mut self.table {
                    table.cell.clear();
                }
            }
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
            TagEnd::TableHead | TagEnd::TableRow => {
                if let Some(table) = &mut self.table {
                    table.finish_row();
                }
            }
            TagEnd::Table => self.render_table(),
            _ => {}
        }
    }

    fn render_table(&mut self) {
        let Some(table) = self.table.take() else {
            return;
        };
        self.blank_line();
        for (index, row) in table.rows.into_iter().enumerate() {
            let columns = row.len();
            self.line_prefix();
            for (cell_index, cell) in row.into_iter().enumerate() {
                if cell_index > 0 {
                    self.document.push(" | ", Style::default());
                }
                for span in cell {
                    self.document.push(span.text, span.style);
                }
            }
            self.newline();
            if index == 0 {
                self.line_prefix();
                let separator = (0..columns).map(|_| "---").collect::<Vec<_>>().join(" | ");
                self.document.push(separator, Style::default());
                self.newline();
            }
        }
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
            .flat_map(|line| &line.spans)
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
        assert_eq!(plain, "a | b\n--- | ---\n");
        assert!(rendered.contains("\x1b[3m"));
        assert!(rendered.contains("\x1b[2m"));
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
        assert!(plain.contains("a | b"));
        assert!(rendered.contains('\x1b'));
    }
}
