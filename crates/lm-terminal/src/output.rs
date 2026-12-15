use std::io::{self, Write};

use crate::{sanitize, ui_markdown};

/// Application result, before choosing a representation for stdout.
#[derive(Debug)]
pub enum CommandOutput {
    Text(String),
    Transcript {
        metadata: String,
        turns: Vec<SavedTurn>,
    },
}

/// The prompt and final response or run status, excluding internal messages.
#[derive(Debug)]
pub struct SavedTurn {
    pub id: usize,
    pub prompt: String,
    pub reply: SavedReply,
}

#[derive(Debug)]
pub enum SavedReply {
    Response(String),
    Status(String),
}

impl From<String> for CommandOutput {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl CommandOutput {
    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Transcript { .. } => None,
        }
    }
}

pub(crate) fn write_transcript(
    out: &mut impl Write,
    metadata: &str,
    turns: &[SavedTurn],
    terminal_width: Option<usize>,
) -> io::Result<()> {
    if !metadata.is_empty() {
        out.write_all(sanitize(metadata).as_bytes())?;
        if !turns.is_empty() {
            writeln!(out)?;
        }
    }
    for (index, turn) in turns.iter().enumerate() {
        if index > 0 {
            writeln!(out)?;
        }
        writeln!(out, "{}  User:", turn.id)?;
        let prompt = clean_body(&turn.prompt);
        write_body(out, &prompt)?;
        let response = match &turn.reply {
            SavedReply::Response(response) => response,
            SavedReply::Status(status) => {
                writeln!(
                    out,
                    "\n{:width$}Status: {}",
                    "",
                    sanitize(status),
                    width = turn.id.to_string().len() + 2
                )?;
                continue;
            }
        };
        writeln!(
            out,
            "\n{:width$}Assistant:",
            "",
            width = turn.id.to_string().len() + 2
        )?;
        let response = clean_body(response);
        if let Some(width) = terminal_width {
            ui_markdown::write(out, &response, width)?;
        } else if index + 1 == turns.len() {
            // Like other plain command results, terminate with exactly one LF.
            let last = response.trim_end_matches('\n');
            if !last.is_empty() {
                writeln!(out, "{last}")?;
            }
        } else {
            write_body(out, &response)?;
        }
    }
    out.flush()
}

fn clean_body(text: &str) -> String {
    let clean = sanitize(text);
    if clean.is_empty() {
        "(empty)".into()
    } else {
        clean
    }
}

fn write_body(out: &mut impl Write, body: &str) -> io::Result<()> {
    out.write_all(body.as_bytes())?;
    if !body.ends_with('\n') {
        writeln!(out)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format_full_session_history(turns: &[(&str, &str)]) -> String {
        let turns = turns
            .iter()
            .enumerate()
            .map(|(i, &(prompt, response))| SavedTurn {
                id: i + 1,
                prompt: prompt.into(),
                reply: SavedReply::Response(response.into()),
            })
            .collect::<Vec<_>>();
        let mut output = Vec::new();
        write_transcript(&mut output, "", &turns, None).unwrap();
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn terminal_history_uses_the_table_layout_at_the_current_width() {
        let turns = [SavedTurn {
            id: 1,
            prompt: "Check the tools".into(),
            reply: SavedReply::Response("| Tool | Status |\n| --- | --- |\n| read | OK |".into()),
        }];
        let mut output = Vec::new();
        write_transcript(&mut output, "", &turns, Some(11)).unwrap();
        let plain = sanitize(&String::from_utf8(output).unwrap());
        assert_eq!(
            plain,
            "1  User:\nCheck the tools\n\n   Assistant:\nTool\n┊│ Status\nread │ OK\n"
        );
    }

    #[test]
    fn full_history_preserves_multiline_bodies_and_long_unicode_text() {
        let prompt = format!(
            "  Review:\n\n```rust\n    {}\n```\n\n",
            "界e\u{301}".repeat(150)
        );
        let response = format!("\n  Answer  \n{}", "z".repeat(200));
        assert_eq!(
            format_full_session_history(&[(&prompt, &response)]),
            format!("1  User:\n{prompt}\n   Assistant:\n{response}\n")
        );
    }

    #[test]
    fn full_history_handles_empty_bodies_controls_and_multi_digit_ids() {
        assert_eq!(format_full_session_history(&[]), "");
        assert_eq!(
            format_full_session_history(&[("", "\x1b[31mred\x1b[0m\x07\r\n\ttext")]),
            "1  User:\n(empty)\n\n   Assistant:\nred\n    text\n"
        );
        assert_eq!(
            format_full_session_history(&[(" \n", "\x00")]),
            "1  User:\n \n\n   Assistant:\n(empty)\n"
        );
        let turns = vec![("hello", "world"); 10];
        assert!(format_full_session_history(&turns).ends_with(
            "9  User:\nhello\n\n   Assistant:\nworld\n\n10  User:\nhello\n\n    Assistant:\nworld\n"
        ));
    }
}
