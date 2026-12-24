use crate::ui_text::display_width;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;

/// Single-line input with Readline-style shortcuts. The caller owns terminal
/// modes, submission, cancellation and navigation outside the line.
#[derive(Default)]
pub(crate) struct LineEditor {
    text: String,
    cursor: usize,
}

impl LineEditor {
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Return the visible text and cursor column within a cell budget.
    /// The caller reserves a separate cell for the cursor at end of line.
    pub fn visible(&self, mut width: usize) -> (&str, usize) {
        let (before, after) = self.text.split_at(self.cursor);
        let mut start = self.cursor;
        let mut end = self.cursor;
        let mut column = 0;
        // Keep the grapheme that Delete would remove in view.
        let reserved = after.graphemes(true).next().map_or(0, display_width);
        for cluster in before.graphemes(true).rev() {
            let cells = display_width(cluster);
            if cells > width.saturating_sub(reserved) {
                break;
            }
            width -= cells;
            column += cells;
            start -= cluster.len();
        }
        for cluster in after.graphemes(true) {
            let cells = display_width(cluster);
            if cells > width {
                break;
            }
            width -= cells;
            end += cluster.len();
        }
        (&self.text[start..end], column)
    }

    /// Insert sanitized single-line text. Returns whether the text changed.
    pub fn paste(&mut self, text: &str) -> bool {
        let (before, after) = self.text.split_at(self.cursor);
        let mut fragment = String::new();
        let mut space = false;
        for ch in crate::sanitize(text).chars() {
            if ch.is_whitespace() {
                space = !fragment.is_empty() || (!before.is_empty() && !before.ends_with(' '));
            } else {
                if space {
                    fragment.push(' ');
                    space = false;
                }
                fragment.push(ch);
            }
        }
        if space && !after.is_empty() && !after.starts_with(' ') {
            fragment.push(' ');
        }
        self.insert(&fragment);
        !fragment.is_empty()
    }

    fn insert(&mut self, text: &str) {
        if !text.is_empty() {
            self.text.insert_str(self.cursor, text);
            self.cursor += text.len();
        }
    }

    /// Returns true for text edits, false for cursor movement or ignored keys.
    pub fn edit(&mut self, key: impl Into<KeyEvent>) -> bool {
        use KeyCode::*;
        let key = key.into();
        if key.kind == KeyEventKind::Release {
            return false;
        }
        let old_len = self.text.len();
        let modifiers = key.modifiers - KeyModifiers::SHIFT;
        const CTRL: KeyModifiers = KeyModifiers::CONTROL;
        const ALT: KeyModifiers = KeyModifiers::ALT;
        const NONE: KeyModifiers = KeyModifiers::NONE;
        let pos = self.cursor;
        let (before, after) = self.text.split_at(pos);
        let prev = || {
            before
                .grapheme_indices(true)
                .next_back()
                .map_or(0, |(i, _)| i)
        };
        let next = || pos + after.graphemes(true).next().map_or(0, str::len);
        let prev_word = || {
            before
                .unicode_word_indices()
                .next_back()
                .map_or(0, |(i, _)| i)
        };
        let next_word = || {
            after
                .unicode_word_indices()
                .next()
                .map_or(self.text.len(), |(i, word)| pos + i + word.len())
        };
        match (key.code, modifiers) {
            (Char('b' | 'B') | Left, ALT) | (Left, CTRL) => self.cursor = prev_word(),
            (Char('f' | 'F') | Right, ALT) | (Right, CTRL) => self.cursor = next_word(),
            (Left, NONE) | (Char('b'), CTRL) => self.cursor = prev(),
            (Right, NONE) | (Char('f'), CTRL) => self.cursor = next(),
            (Home, NONE) | (Char('a'), CTRL) => self.cursor = 0,
            (End, NONE) | (Char('e'), CTRL) => self.cursor = self.text.len(),
            (Backspace, ALT) => self.delete(prev_word()..pos),
            (Char('d' | 'D') | Delete, ALT) => self.delete(pos..next_word()),
            (Backspace, NONE) | (Char('h'), CTRL) => self.delete(prev()..pos),
            (Delete, NONE) | (Char('d'), CTRL) => self.delete(pos..next()),
            (Char('u'), CTRL) => self.delete(0..pos),
            (Char('k'), CTRL) => self.delete(pos..self.text.len()),
            (Char('w'), CTRL) | (Backspace, CTRL) => {
                let start = before
                    .trim_end()
                    .trim_end_matches(|c: char| !c.is_whitespace())
                    .len();
                self.delete(start..pos);
            }
            (Char(c), NONE) if !c.is_control() => self.insert(c.encode_utf8(&mut [0; 4])),
            _ => {}
        }
        self.text.len() != old_len
    }

    fn delete(&mut self, range: std::ops::Range<usize>) {
        if !range.is_empty() {
            self.cursor = range.start;
            self.text.replace_range(range, "");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_motion_and_ignored_keys_do_not_signal_edits() {
        let mut line = LineEditor::default();
        assert!(!line.edit(KeyCode::Backspace));
        assert!(line.edit(KeyCode::Char('e')));
        assert!(line.edit(KeyCode::Char('\u{301}')));
        assert!(!line.edit(KeyCode::Left));
        assert_eq!(line.visible(1), ("e\u{301}", 0));
        assert!(!line.edit(KeyCode::Right));
        assert!(!line.edit(KeyCode::Enter));
        assert!(line.edit(KeyCode::Backspace));
        assert_eq!(line.text(), "");
    }

    #[test]
    fn scrolls_in_cells_without_splitting_graphemes() {
        let mut line = LineEditor::default();
        assert!(line.paste("a界e\u{301}"));
        assert_eq!(line.visible(3), ("界e\u{301}", 3));
        assert_eq!(line.visible(0), ("", 0));
        line.edit(KeyCode::Left);
        assert_eq!(line.visible(2), ("e\u{301}", 0));
        line.edit(KeyCode::Home);
        assert_eq!(line.visible(2), ("a", 0));
    }

    #[test]
    fn cursor_tracks_joined_emoji_in_terminal_cells() {
        let mut line = LineEditor::default();
        line.paste("a👩‍💻b");
        line.edit(KeyCode::Left);
        assert_eq!(line.visible(4), ("a👩‍💻b", 3));
        assert_eq!(line.visible(3), ("👩‍💻b", 2));
    }

    #[test]
    fn scrolling_keeps_the_delete_target_visible() {
        let mut line = LineEditor::default();
        line.paste("abcdefghijklm界");
        line.edit(KeyCode::Left);
        assert_eq!(line.visible(8), ("hijklm界", 6));
        line.edit(KeyCode::Left);
        assert_eq!(line.visible(8), ("fghijklm", 7));
        line.edit(KeyCode::Delete);
        assert_eq!(line.visible(8), ("ghijkl界", 6));
    }

    #[test]
    fn alt_word_motion_and_deletion() {
        let mut line = LineEditor::default();
        let alt = |code| KeyEvent::new(code, KeyModifiers::ALT);
        for c in "one two".chars() {
            line.edit(KeyCode::Char(c));
        }
        line.edit(alt(KeyCode::Left));
        assert_eq!(line.cursor, 4);
        line.edit(alt(KeyCode::Right));
        assert_eq!(line.cursor, 7);
        for key in ['t', 'u', 'l', 'c'] {
            line.edit(alt(KeyCode::Char(key)));
        }
        assert_eq!(line.text(), "one two");
        line.edit(alt(KeyCode::Backspace));
        assert_eq!(line.text(), "one ");
        line.edit(KeyCode::Home);
        line.edit(alt(KeyCode::Char('d')));
        assert_eq!(line.text(), " ");
    }

    #[test]
    fn paste_preserves_separators_between_words() {
        for (query, cursor, paste, expected) in [
            ("fix", 3, " login", "fix login"),
            ("fix login", 4, " user\t", "fix user login"),
            ("", 0, "  fixlogin\n", "fixlogin"),
            ("fixlogin", 3, " ", "fix login"),
        ] {
            let mut line = LineEditor::default();
            line.insert(query);
            line.cursor = cursor;
            line.paste(paste);
            assert_eq!(line.text(), expected);
        }
    }
}
