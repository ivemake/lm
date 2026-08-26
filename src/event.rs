use std::path::Path;

use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Success,
    Failure { kind: String, message: String },
    Skipped,
    Denied,
}

impl Outcome {
    pub fn succeeded(&self) -> bool {
        matches!(self, Self::Success)
    }
}

#[derive(Clone, Debug)]
pub struct EditSnapshot {
    pub(crate) start_line: usize,
    pub(crate) before: Vec<(usize, String)>,
    pub(crate) after: Vec<(usize, String)>,
    pub(crate) old_text: String,
    pub(crate) new_text: String,
    pub(crate) omitted_before: bool,
    pub(crate) omitted_after: bool,
}

impl EditSnapshot {
    /// Capture location and context before the edit tool mutates the file.
    pub fn capture(cwd: &Path, args: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(args).ok()?;
        let path = value.get("path")?.as_str()?;
        let old_text = value.get("old_text")?.as_str()?.to_owned();
        let new_text = value.get("new_text")?.as_str()?.to_owned();
        let path = Path::new(path);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };
        let source = std::fs::read_to_string(path).ok()?;
        let mut matches = source.match_indices(&old_text);
        let (index, _) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }

        let lines: Vec<&str> = source.lines().collect();
        let start_line = source[..index]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
            + 1;
        let old_line_count = old_text.lines().count().max(1);
        let start_index = start_line.saturating_sub(1);
        let before_start = start_index.saturating_sub(2);
        let before = lines[before_start..start_index.min(lines.len())]
            .iter()
            .enumerate()
            .map(|(offset, line)| (before_start + offset + 1, (*line).to_owned()))
            .collect();
        let after_start = (start_index + old_line_count).min(lines.len());
        let after_end = (after_start + 2).min(lines.len());
        let after = lines[after_start..after_end]
            .iter()
            .enumerate()
            .map(|(offset, line)| (after_start + offset + 1, (*line).to_owned()))
            .collect();

        Some(Self {
            start_line,
            before,
            after,
            old_text,
            new_text,
            omitted_before: before_start > 0,
            omitted_after: after_end < lines.len(),
        })
    }
}

#[derive(Clone, Debug)]
pub enum ProgressEvent {
    CompletionCall,
    TextDelta(String),
    ModelTurnFinished,
    ToolCall {
        name: String,
        internal_call_id: String,
        args: String,
        edit_snapshot: Option<EditSnapshot>,
    },
    ToolResult {
        name: String,
        internal_call_id: String,
        args: String,
        result: String,
        outcome: Outcome,
    },
    InvalidToolCall {
        name: String,
        args: Option<String>,
    },
    AuthDeviceCode {
        url: String,
        code: String,
    },
    AuthWaiting,
}
