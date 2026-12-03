#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeaderError {
    MissingDelimiter,
    TooLarge,
}

/// Split the text after an opening `---` line into frontmatter and body.
/// Return `None` if there is no closing delimiter. Both slices are verbatim.
pub fn split_at_closing_delimiter(rest: &str) -> Option<(&str, &str)> {
    split_header(rest, None).ok()
}

/// The optional byte limit excludes the closing delimiter.
pub(crate) fn split_header(
    rest: &str,
    max_header_bytes: Option<usize>,
) -> Result<(&str, &str), HeaderError> {
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return Ok((&rest[..offset], &rest[offset + line.len()..]));
        }
        offset += line.len();
        if max_header_bytes.is_some_and(|max| offset > max) {
            return Err(HeaderError::TooLarge);
        }
    }
    Err(HeaderError::MissingDelimiter)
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

    #[test]
    fn header_limit_counts_bytes_and_excludes_delimiter_and_body() {
        const LIMIT: usize = 16 * 1024;
        let header = format!("#{}\n", "é".repeat((LIMIT - 2) / 2));
        let body = "  Body\r\n---\r\n";
        let text = format!("{header}--- \r\n{body}");
        assert_eq!(header.len(), LIMIT);
        assert_eq!(
            split_header(&text, Some(LIMIT)),
            Ok((header.as_str(), body))
        );
        assert_eq!(
            split_header(&text, Some(LIMIT - 1)),
            Err(HeaderError::TooLarge)
        );
        assert_eq!(
            split_header(&header, Some(LIMIT)),
            Err(HeaderError::MissingDelimiter)
        );
        assert_eq!(
            split_header(&header, Some(LIMIT - 1)),
            Err(HeaderError::TooLarge)
        );
    }
}
