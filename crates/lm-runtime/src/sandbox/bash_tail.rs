use std::collections::VecDeque;

pub(super) const MAX_BYTES: usize = 50 * 1024;
const MAX_LINES: u64 = 2_000;

#[derive(Default)]
pub(super) struct Tail {
    bytes: VecDeque<u8>,
    // Last evicted byte, to distinguish a complete first line from a fragment.
    before: Option<u8>,
    newlines: u64,
    line_bytes: u64,
    last_complete_line_bytes: u64,
    pending_utf8: Vec<u8>,
}

impl Tail {
    pub(super) fn push(&mut self, chunk: &[u8]) {
        if self.pending_utf8.is_empty() {
            self.decode(chunk);
        } else {
            let mut bytes = std::mem::take(&mut self.pending_utf8);
            bytes.extend_from_slice(chunk);
            self.decode(&bytes);
        }
    }

    fn decode(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            match std::str::from_utf8(bytes) {
                Ok(text) => {
                    self.push_text(text.as_bytes());
                    break;
                }
                Err(error) => {
                    let (valid, rest) = bytes.split_at(error.valid_up_to());
                    self.push_text(valid);
                    if let Some(len) = error.error_len() {
                        self.push_text("�".as_bytes());
                        bytes = &rest[len..];
                    } else {
                        self.pending_utf8.extend_from_slice(rest);
                        break;
                    }
                }
            }
        }
    }

    fn push_text(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.line_bytes += 1;
            if byte == b'\n' {
                self.newlines += 1;
                self.last_complete_line_bytes = std::mem::take(&mut self.line_bytes);
            }
        }
        if bytes.len() > MAX_BYTES {
            let start = bytes.len() - MAX_BYTES;
            self.before = Some(bytes[start - 1]);
            self.bytes.clear();
            self.bytes.extend(&bytes[start..]);
        } else {
            let evict = (self.bytes.len() + bytes.len()).saturating_sub(MAX_BYTES);
            if evict > 0 {
                self.before = self.bytes.drain(..evict).next_back();
            }
            self.bytes.extend(bytes);
        }
    }

    fn total_lines(&self) -> u64 {
        self.newlines + u64::from(self.line_bytes != 0)
    }

    pub(super) fn truncated(&self) -> bool {
        self.before.is_some() || self.total_lines() > MAX_LINES
    }

    pub(super) fn finish_decoding(&mut self) {
        if !self.pending_utf8.is_empty() {
            self.pending_utf8.clear();
            self.push_text("�".as_bytes());
        }
    }

    pub(super) fn finish(mut self) -> (String, Option<String>) {
        let total = self.total_lines();
        let truncated = self.truncated();
        let last_line_bytes = if self.line_bytes == 0 {
            self.last_complete_line_bytes
        } else {
            self.line_bytes
        };
        let bytes = self.bytes.make_contiguous();
        let to_text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).expect("UTF-8 tail");
        if !truncated {
            return (to_text(bytes), None);
        }
        if last_line_bytes > MAX_BYTES as u64 {
            let start = bytes.iter().position(|byte| byte & 0xC0 != 0x80).unwrap();
            return (
                to_text(&bytes[start..]),
                Some(format!(
                    "Showing last 50.0KB of line {total} (line is {:.1}KB)",
                    last_line_bytes as f64 / 1024.0
                )),
            );
        }
        let mut bytes = &*bytes;
        if self.before.is_some_and(|byte| byte != b'\n') {
            // The final line fits, so there is a newline before it in this window.
            let newline = bytes.iter().position(|&byte| byte == b'\n').unwrap();
            bytes = &bytes[newline + 1..];
        }
        let mut kept = 1;
        // Ignore the last byte: a trailing newline terminates the last line,
        // rather than separating it from another line.
        for (index, &byte) in bytes[..bytes.len() - 1].iter().enumerate().rev() {
            if byte == b'\n' {
                if kept == MAX_LINES {
                    bytes = &bytes[index + 1..];
                    break;
                }
                kept += 1;
            }
        }
        let limit = if kept == MAX_LINES {
            ""
        } else {
            " (50.0KB limit)"
        };
        (
            to_text(bytes),
            Some(format!(
                "Showing lines {}-{total} of {total}{limit}",
                total - kept + 1
            )),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(bytes: &[u8], chunk_size: usize) -> (String, Option<String>) {
        let mut tail = Tail::default();
        for chunk in bytes.chunks(chunk_size) {
            tail.push(chunk);
        }
        tail.finish_decoding();
        tail.finish()
    }

    #[test]
    fn bash_tail_preserves_small_output_and_exact_limits() {
        for input in [
            "",
            "\n",
            "\r\n\nblank lines and trailing space \t",
            &"\n".repeat(2_000),
            &"x".repeat(MAX_BYTES),
        ] {
            assert_eq!(collect(input.as_bytes(), 17), (input.to_owned(), None));
        }
        let (text, notice) = collect(&vec![b'x'; MAX_BYTES + 1], 17);
        assert_eq!(text, "x".repeat(MAX_BYTES));
        assert_eq!(
            notice.as_deref(),
            Some("Showing last 50.0KB of line 1 (line is 50.0KB)")
        );
    }

    #[test]
    fn bash_tail_counts_lines_and_chooses_binding_limit() {
        let input = format!("discard\n{}last", "x\n".repeat(1_999));
        let (text, notice) = collect(input.as_bytes(), 61);
        assert_eq!(text, format!("{}last", "x\n".repeat(1_999)));
        assert_eq!(notice.as_deref(), Some("Showing lines 2-2001 of 2001"));

        let input = format!("{}{}", "x".repeat(MAX_BYTES), "\n".repeat(2_001));
        let (text, notice) = collect(input.as_bytes(), input.len());
        assert_eq!(text, "\n".repeat(2_000));
        assert_eq!(notice.as_deref(), Some("Showing lines 2-2001 of 2001"));

        let input = "x".repeat(100) + "\n";
        let (text, notice) = collect(input.repeat(10_000).as_bytes(), 61);
        assert_eq!(text, input.repeat(506));
        assert_eq!(
            notice.as_deref(),
            Some("Showing lines 9495-10000 of 10000 (50.0KB limit)")
        );

        let input = format!("{}\n\nlast", "x".repeat(MAX_BYTES));
        let (text, notice) = collect(input.as_bytes(), 61);
        assert_eq!(text, "\nlast");
        assert_eq!(
            notice.as_deref(),
            Some("Showing lines 2-3 of 3 (50.0KB limit)")
        );
    }

    #[test]
    fn bash_tail_is_utf8_safe_and_budgets_lossy_expansion() {
        let raw = b"split \xf0\x9f\x8c\x8d invalid \x80\xe2\x82";
        assert_eq!(
            collect(raw, 1),
            (String::from_utf8_lossy(raw).into_owned(), None)
        );
        let raw = vec![0x80; MAX_BYTES / 3 + 1];
        let (text, notice) = collect(&raw, 13);
        assert_eq!(text, "�".repeat(MAX_BYTES / 3));
        assert!(notice.unwrap().starts_with("Showing last 50.0KB"));

        let input = format!("{}{}\n", "\n".repeat(99), "🌍".repeat(30_720 - 1) + "abc");
        let (text, notice) = collect(input.as_bytes(), 3);
        assert_eq!(text, &input[input.len() - MAX_BYTES..]);
        assert_eq!(
            notice.as_deref(),
            Some("Showing last 50.0KB of line 100 (line is 120.0KB)")
        );
    }
}
