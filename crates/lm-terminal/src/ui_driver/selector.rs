use super::{InputMode, TerminalInput, input_error, render_error, terminal_events};
use crate::{
    line_editor::LineEditor,
    ui_text::{clip_to_width, display_width},
};
use crossterm::{
    cursor::MoveTo,
    event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    queue,
    style::{Attribute, SetAttribute},
    terminal::{Clear, ClearType, size},
};
use futures::StreamExt;
use lm_core::{Cancellation, Error, Result};
use std::io::{self, IsTerminal, Write};
use unicode_segmentation::UnicodeSegmentation;

/// A session UUID, compact age and a sanitized, single-line first prompt.
pub struct SessionRow {
    pub id: String,
    pub age: String,
    pub current: bool,
    pub prompt: String,
}

pub fn require_session_terminal() -> Result<()> {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(Error::Message("interactive selection requires a terminal on stdin and stderr. Use `lm switch UUID` to select directly".into()));
    }
    Ok(())
}

/// Return the original row index on Enter, or None on dismissal.
/// Call [`require_session_terminal`] before loading the rows.
pub async fn select_session(
    rows: &[SessionRow],
    cancellation: &Cancellation,
) -> Result<Option<usize>> {
    if rows.is_empty() {
        writeln!(io::stderr(), "No sessions found.").map_err(render_error)?;
        return Ok(None);
    }
    let mut selector = Selector::new(rows);
    let mut guard = TerminalInput::start(InputMode::Selector).map_err(input_error)?;
    let mut events = terminal_events();
    let mut dimensions = size().unwrap_or((80, 24));
    let mut frame = Vec::new();
    let selected = loop {
        frame.clear();
        selector
            .draw(&mut frame, dimensions)
            .map_err(render_error)?;
        io::stderr().write_all(&frame).map_err(render_error)?;
        let event = tokio::select! {
            _ = cancellation.cancelled() => return Err(Error::Interrupted),
            event = events.next() => event.ok_or_else(|| Error::Message("terminal input closed".into()))?.map_err(input_error)?,
        };
        match event {
            Event::Resize(w, h) => dimensions = (w, h),
            Event::Paste(text) => selector.paste(&text),
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Esc => break None,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Err(Error::Interrupted);
                }
                KeyCode::Enter => {
                    if let Some(&index) = selector.matches.get(selector.selected) {
                        break Some(index);
                    }
                }
                _ => selector.edit(key),
            },
            _ => {}
        }
    };
    drop(events);
    guard.restore().map_err(input_error)?;
    Ok(selected)
}

struct Selector<'a> {
    rows: &'a [SessionRow],
    searchable: Vec<String>,
    query: LineEditor,
    matches: Vec<usize>,
    selected: usize,
    offset: usize,
}

impl<'a> Selector<'a> {
    fn new(rows: &'a [SessionRow]) -> Self {
        Self {
            rows,
            searchable: rows.iter().map(|row| row.prompt.to_lowercase()).collect(),
            query: LineEditor::default(),
            matches: (0..rows.len()).collect(),
            selected: 0,
            offset: 0,
        }
    }

    fn paste(&mut self, text: &str) {
        if self.query.paste(text) {
            self.filter();
        }
    }

    fn edit(&mut self, key: impl Into<KeyEvent>) {
        use KeyCode::*;
        let key = key.into();
        let modifiers = key.modifiers - KeyModifiers::SHIFT;
        const CTRL: KeyModifiers = KeyModifiers::CONTROL;
        const NONE: KeyModifiers = KeyModifiers::NONE;
        match (key.code, modifiers) {
            (Up, NONE) | (Char('p'), CTRL) if !self.matches.is_empty() => {
                self.selected = self
                    .selected
                    .checked_sub(1)
                    .unwrap_or(self.matches.len() - 1);
            }
            (Down, NONE) | (Char('n'), CTRL) if !self.matches.is_empty() => {
                self.selected = (self.selected + 1) % self.matches.len();
            }
            _ if self.query.edit(key) => self.filter(),
            _ => {}
        }
    }

    fn filter(&mut self) {
        let query = self.query.text().to_lowercase();
        self.matches.clear();
        self.matches.extend(
            self.searchable
                .iter()
                .enumerate()
                .filter_map(|(i, prompt)| prompt.contains(&query).then_some(i)),
        );
        self.selected = 0;
        self.offset = 0;
    }

    fn draw(&mut self, out: &mut impl Write, (cols, lines): (u16, u16)) -> io::Result<()> {
        // A PTY can report a successful size query before its dimensions are set.
        let (cols, lines) = match (cols, lines) {
            (0, _) | (_, 0) => (80, 24),
            size => size,
        };
        let width = usize::from(cols);
        let margin = if width >= 20 { 2 } else { 0 };
        let header = u16::from(lines >= 7);
        let top = header + if lines >= 5 { 2 } else { 1 };
        let footer = "↑↓ navigate  ↵ switch  esc cancel";
        let show_help = lines >= 5 && width >= display_width(footer) + margin * 2;
        let height = usize::from(lines.saturating_sub(top + if show_help { 2 } else { 0 }));
        queue!(out, Clear(ClearType::All), MoveTo(margin as u16, header))?;
        let cursor = self.draw_query(out, width.saturating_sub(2 * margin))?;
        if height > 0 {
            self.offset = self
                .offset
                .min(self.selected)
                .max((self.selected + 1).saturating_sub(height))
                .min(self.matches.len().saturating_sub(height));
            let visible = &self.matches[self.offset..self.matches.len().min(self.offset + height)];
            if visible.is_empty() {
                queue!(out, MoveTo(margin as u16, top))?;
                let mut remaining = width - 2 * margin;
                write!(
                    out,
                    "{}",
                    clip_to_width("No matching sessions", &mut remaining)
                )?;
            }
            let query = self.query.text().to_lowercase();
            for (i, &index) in visible.iter().enumerate() {
                queue!(out, MoveTo(0, top + i as u16))?;
                self.rows[index].draw(
                    out,
                    width,
                    margin,
                    self.offset + i == self.selected,
                    &self.searchable[index],
                    &query,
                )?;
            }
            if show_help {
                let y = top + visible.len().max(1) as u16 + 1;
                queue!(out, MoveTo(margin as u16, y))?;
                write!(out, "{footer}")?;
            }
        }
        queue!(out, MoveTo((margin + cursor) as u16, header))?;
        Ok(())
    }

    fn draw_query(&self, out: &mut impl Write, width: usize) -> io::Result<usize> {
        let counter = format!("{}/{}", self.matches.len(), self.rows.len());
        let show_count = width >= counter.len() + 8;
        let field = if show_count {
            width - counter.len() - 2
        } else {
            width
        };
        let mut budget = field.saturating_sub(1);
        let label = clip_to_width("❯ ", &mut budget);
        let (query, cells) = self.query.visible(budget);
        write!(out, "{label}{query}")?;
        if show_count {
            write!(
                out,
                "{:gap$}{counter}",
                "",
                gap = budget - display_width(query) + 3
            )?;
        }
        Ok(display_width(label) + cells)
    }
}

impl SessionRow {
    fn excerpt(&self, lower: &str, query: &str, remaining: &mut usize) -> &str {
        let width = *remaining;
        let prefix = clip_to_width(&self.prompt, remaining);
        if query.is_empty()
            || prefix.len() == self.prompt.len()
            || prefix.to_lowercase().contains(query)
        {
            return prefix;
        }

        // Lowercasing can change byte lengths (e.g. İ), so map the match
        // back to the original grapheme before slicing the prompt.
        let Some(offset) = lower.find(query) else {
            return prefix;
        };
        let start = if self.prompt.is_ascii() {
            offset
        } else {
            let count = lower[..offset].chars().count();
            self.prompt
                .grapheme_indices(true)
                .flat_map(|(i, cluster)| {
                    cluster.chars().flat_map(char::to_lowercase).map(move |_| i)
                })
                .nth(count)
                .unwrap_or(0)
        };
        *remaining = width;
        clip_to_width(&self.prompt[start..], remaining)
    }

    fn draw(
        &self,
        out: &mut impl Write,
        width: usize,
        margin: usize,
        selected: bool,
        lower: &str,
        query: &str,
    ) -> io::Result<()> {
        let mut remaining = width - 2 * margin;
        let marker = clip_to_width(if selected { "▸ " } else { "  " }, &mut remaining);
        let current = if self.current && remaining >= 2 {
            "● "
        } else {
            ""
        };
        remaining -= display_width(current);
        let id = if selected && remaining >= 14 {
            self.id
                .get(self.id.len().saturating_sub(8)..)
                .unwrap_or_default()
        } else {
            ""
        };
        if !id.is_empty() {
            remaining -= id.len() + 2;
        }
        // Leave at least eight cells for the prompt before adding the age.
        let show_age = remaining >= self.age.len() + 2 + 8;
        if show_age {
            remaining -= self.age.len() + 2;
        }
        let prompt = self.excerpt(lower, query, &mut remaining);
        if selected {
            queue!(out, SetAttribute(Attribute::Reverse))?;
        }
        write!(
            out,
            "{:margin$}{marker}{current}{prompt}{:pad$}",
            "",
            "",
            pad = remaining
        )?;
        if !id.is_empty() {
            write!(out, "  {id}")?;
        }
        if show_age {
            write!(out, "  ")?;
            queue!(out, SetAttribute(Attribute::Dim))?;
            write!(out, "{}", self.age)?;
        }
        write!(out, "{:margin$}", "")?;
        queue!(out, SetAttribute(Attribute::Reset))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(prompts: &[&str]) -> Vec<SessionRow> {
        prompts
            .iter()
            .enumerate()
            .map(|(i, prompt)| SessionRow {
                id: format!("00000000-0000-4000-8000-{i:012}"),
                age: "2m ago".into(),
                current: false,
                prompt: prompt.to_string(),
            })
            .collect()
    }

    fn render(selector: &mut Selector, size: (u16, u16)) -> String {
        let mut frame = Vec::new();
        selector.draw(&mut frame, size).unwrap();
        String::from_utf8(frame).unwrap()
    }

    #[test]
    fn header_counts_all_matches_and_current_marker_stays_with_its_session() {
        let mut items = rows(&["Implement authentication", "Review auth", "OAuth", "other"]);
        items[1].current = true;
        let mut selector = Selector::new(&items);
        for c in "auth".chars() {
            selector.edit(KeyCode::Char(c));
        }
        let frame = render(&mut selector, (52, 8));
        assert!(frame.contains(&format!("❯ auth{}3/4", " ".repeat(39))));
        assert!(frame.contains("▸ Implement authentication"));
        assert!(frame.contains("    ● Review auth"));
        assert!(frame.contains("    OAuth"));
        assert!(frame.contains("↑↓ navigate  ↵ switch  esc cancel"));
        selector.edit(KeyCode::Down);
        let short = render(&mut selector, (52, 5));
        assert!(short.contains("3/4"));
        assert!(short.contains("▸ ● Review auth"));
        assert!(!short.contains("Implement authentication"));
        selector.edit(KeyCode::Char('z'));
        let empty = render(&mut selector, (52, 8));
        assert!(empty.contains("0/4") && empty.contains("No matching sessions"));
        assert!(!empty.contains('●'));
    }

    #[test]
    fn highlight_spans_full_row_and_dim_age_ends_at_right_margin() {
        let items = rows(&["界 wide"]);
        for selected in [true, false] {
            let mut out = Vec::new();
            items[0]
                .draw(&mut out, 36, 2, selected, "界 wide", "")
                .unwrap();
            let row = String::from_utf8(out).unwrap();
            assert_eq!(row.starts_with("\x1b[7m"), selected);
            assert!(row.ends_with("\x1b[2m2m ago  \x1b[0m"));
            assert_eq!(display_width(&crate::sanitize(&row)), 36);
        }
    }

    #[test]
    fn selected_id_distinguishes_identical_prompts() {
        let items = rows(&["same", "same"]);
        let mut selector = Selector::new(&items);
        let first = render(&mut selector, (48, 8));
        assert!(first.contains("00000000"));
        assert!(!first.contains("00000001"));
        selector.edit(KeyCode::Down);
        let second = render(&mut selector, (48, 8));
        assert!(second.contains("00000001"));
        assert!(!second.contains("00000000"));
    }

    #[test]
    fn clipped_rows_show_the_match_in_original_case() {
        let items = rows(&[
            "İ long shared prefix that fills the row 界Needle",
            "Needle at the start",
        ]);
        let mut selector = Selector::new(&items);
        selector.paste("needle");
        let frame = render(&mut selector, (36, 8));
        assert!(frame.contains("▸ Needle"));
        assert!(frame.contains("Needle at the start"));
        assert!(render(&mut selector, (90, 8)).contains("İ long shared prefix"));
    }

    #[test]
    fn filtering_preserves_indices_and_resets_navigation() {
        let items = rows(&["other", "OAuth", "authentication"]);
        let mut selector = Selector::new(&items);
        selector.edit(KeyCode::Down);
        for c in "AuTh".chars() {
            selector.edit(KeyCode::Char(c));
        }
        assert_eq!(selector.matches, [1, 2]);
        assert_eq!(selector.selected, 0);
        selector.edit(KeyCode::Up);
        assert_eq!(selector.selected, 1);
        selector.edit(KeyCode::Down);
        assert_eq!(selector.selected, 0);
        selector.edit(KeyCode::Down);
        assert_eq!(selector.selected, 1);
        selector.edit(KeyCode::Char('界'));
        assert!(selector.matches.is_empty());
        selector.edit(KeyCode::Up);
        selector.edit(KeyCode::Down);
        assert_eq!(selector.selected, 0);
        assert!(render(&mut selector, (80, 4)).contains("No matching sessions"));
        selector.edit(KeyCode::Backspace);
        assert_eq!(selector.matches, [1, 2]);
        assert_eq!(selector.selected, 0);
    }

    #[test]
    fn editing_at_the_cursor_updates_matches_and_preserves_selection_on_motion() {
        let items = rows(&["auth", "author", "other"]);
        let mut selector = Selector::new(&items);
        for c in "auh".chars() {
            selector.edit(KeyCode::Char(c));
        }
        selector.edit(KeyCode::Left);
        selector.edit(KeyCode::Char('t'));
        assert_eq!(selector.matches, [0, 1]);
        selector.edit(KeyCode::Down);
        selector.edit(KeyCode::Home);
        assert_eq!(selector.selected, 1);
        assert!(render(&mut selector, (80, 4)).contains("❯ auth"));
        selector.edit(KeyCode::Delete);
        assert_eq!(selector.query.text(), "uth");
        assert_eq!(selector.selected, 0);
        selector.edit(KeyCode::End);
        selector.edit(KeyCode::Char('e'));
        selector.edit(KeyCode::Char('\u{301}'));
        selector.edit(KeyCode::Backspace);
        assert_eq!(selector.query.text(), "uth");
    }

    #[test]
    fn paste_inserts_sanitized_text_at_the_cursor_and_refilters() {
        let items = rows(&["other", "a界 bc"]);
        let mut selector = Selector::new(&items);
        selector.edit(KeyCode::Char('a'));
        selector.edit(KeyCode::Char('c'));
        selector.edit(KeyCode::Left);
        selector.paste("\x1b[31m界\x1b[0m\r\n  \t b\x03");
        assert_eq!(selector.query.text(), "a界 bc");
        assert_eq!(selector.query.visible(10), ("a界 bc", 5));
        assert_eq!(selector.matches, [1]);
    }

    #[test]
    fn long_queries_grow_and_scroll_with_the_cursor() {
        let mut selector = Selector::new(&[]);
        for c in "界".repeat(100).chars() {
            selector.edit(KeyCode::Char(c));
        }
        assert_eq!(selector.query.text(), "界".repeat(100));
        selector.edit(KeyCode::Home);
        selector.edit(KeyCode::Char('a'));
        assert!(render(&mut selector, (14, 3)).contains("❯ a界"));
        selector.edit(KeyCode::End);
        assert!(render(&mut selector, (14, 3)).contains("❯ 界"));
    }

    #[test]
    fn resize_scrolls_and_clips_at_cell_boundaries() {
        let items = rows(&["first", "second", "界界界界"]);
        let mut selector = Selector::new(&items);
        selector.edit(KeyCode::Down);
        selector.edit(KeyCode::Down);
        let small = render(&mut selector, (7, 2));
        assert!(small.contains("▸ 界界"));
        assert!(!small.contains("界界界"));
        assert!(!small.contains("first"));
        let large = render(&mut selector, (80, 8));
        assert!(large.contains("first"));
        assert!(large.contains("▸ 界界界界"));
    }

    #[test]
    fn unset_terminal_size_still_shows_the_selected_session() {
        let items = rows(&["first", "second"]);
        let mut selector = Selector::new(&items);
        for size in [(0, 0), (0, 8), (80, 0)] {
            assert!(render(&mut selector, size).contains("▸ first"));
        }
    }

    #[test]
    fn excerpt_starts_at_the_whole_matching_grapheme() {
        let items = rows(&["long prefix 👩‍💻 code"]);
        let mut selector = Selector::new(&items);
        selector.paste("💻");
        assert!(render(&mut selector, (6, 3)).contains("▸ 👩‍💻 c"));
    }
}
