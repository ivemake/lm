/// Split the text after an opening `---` line into frontmatter and body.
/// Return `None` if there is no closing delimiter. Preserve the bytes of both slices.
pub fn split_at_closing_delimiter(rest: &str) -> Option<(&str, &str)> {
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return Some((&rest[..offset], &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_delimiter_preserves_header_and_body() {
        assert_eq!(
            split_at_closing_delimiter("key: value\r\n--- \r\n  Body\r\n---\r\n"),
            Some(("key: value\r\n", "  Body\r\n---\r\n"))
        );
        assert_eq!(split_at_closing_delimiter("---"), Some(("", "")));
        assert_eq!(split_at_closing_delimiter("key: value\n ---\n"), None);
    }
}
