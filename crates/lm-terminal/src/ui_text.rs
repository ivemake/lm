use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub fn display_width(value: &str) -> usize {
    value.width()
}

/// Take the prefix that fits, deducting its width from the row's cell budget.
pub fn clip_to_width<'a>(text: &'a str, remaining: &mut usize) -> &'a str {
    for (index, cluster) in text.grapheme_indices(true) {
        let cells = display_width(cluster);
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
    fn emoji_are_measured_and_clipped_as_whole_graphemes() {
        assert_eq!(display_width("👩‍💻"), 2);
        let mut remaining = 3;
        assert_eq!(clip_to_width("a👩‍💻b", &mut remaining), "a👩‍💻");
        assert_eq!(remaining, 0);
        let mut remaining = 1;
        assert_eq!(clip_to_width("❤️", &mut remaining), "");
        assert_eq!(remaining, 1);
    }

    #[test]
    fn terminal_width_handles_wide_and_combining_characters() {
        assert_eq!(display_width("a界e\u{301}"), 4);
    }
}
