use unicode_width::UnicodeWidthChar;

/// Width of one character in terminal cells. Non-printing characters occupy
/// no cells; callers sanitize controls separately when needed.
pub(crate) fn character_width(character: char) -> usize {
    character.width().unwrap_or(0)
}

pub(crate) fn display_width(value: &str) -> usize {
    value.chars().map(character_width).sum()
}

/// Tracks terminal-cell use while wrapping styled text. `advance` reports
/// whether the next character starts a new row and accounts for any prefix on
/// continuation rows.
pub(crate) struct LineWrapper {
    width: usize,
    continuation_width: usize,
    used: usize,
    has_content: bool,
    zero_width_is_content: bool,
}

impl LineWrapper {
    /// Match wrapping that begins only after at least one terminal cell is used.
    pub(crate) fn by_cells(width: usize, continuation_width: usize) -> Self {
        Self::new(width, continuation_width, false)
    }

    /// Match wrapping that begins after any character, including a leading
    /// combining or otherwise zero-width character.
    pub(crate) fn by_content(width: usize, continuation_width: usize) -> Self {
        Self::new(width, continuation_width, true)
    }

    fn new(width: usize, continuation_width: usize, zero_width_is_content: bool) -> Self {
        Self {
            width,
            continuation_width,
            used: 0,
            has_content: false,
            zero_width_is_content,
        }
    }

    pub(crate) fn advance(&mut self, character: char) -> bool {
        let character_width = character_width(character);
        let wrapped = self.has_content && self.used + character_width > self.width;
        if wrapped {
            self.used = self.continuation_width;
        }
        self.used += character_width;
        self.has_content |= self.zero_width_is_content || character_width > 0;
        wrapped
    }

    pub(crate) fn hard_break(&mut self) {
        self.used = 0;
        self.has_content = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_width_handles_wide_and_combining_characters() {
        assert_eq!(display_width("a界e\u{301}"), 4);
    }

    #[test]
    fn wrapping_accounts_for_continuation_prefixes() {
        let mut wrapper = LineWrapper::by_content(4, 2);
        assert!(!wrapper.advance('a'));
        assert!(!wrapper.advance('界'));
        assert!(wrapper.advance('界'));
        assert!(wrapper.advance('x'));
    }
}
