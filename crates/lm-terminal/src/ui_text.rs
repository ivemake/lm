use unicode_width::UnicodeWidthChar;

/// Width of one character in terminal cells. Non-printing characters occupy
/// no cells; callers sanitize controls separately when needed.
pub(crate) fn character_width(character: char) -> usize {
    character.width().unwrap_or(0)
}

pub fn display_width(value: &str) -> usize {
    value.chars().map(character_width).sum()
}

/// Take the prefix that fits, deducting its width from the row's cell budget.
pub(crate) fn clip_to_width<'a>(text: &'a str, remaining: &mut usize) -> &'a str {
    for (index, character) in text.char_indices() {
        let cells = character_width(character);
        if cells > *remaining {
            return &text[..index];
        }
        *remaining -= cells;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_width_handles_wide_and_combining_characters() {
        assert_eq!(display_width("a界e\u{301}"), 4);
    }
}
