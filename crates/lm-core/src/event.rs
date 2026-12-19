use std::{ops::Range, path::PathBuf};

use tokio::sync::mpsc::UnboundedSender;

use crate::{BindMount, PortMapping, ReasoningEffort, RemotePortMapping};

/// Fire-and-forget progress transport. A closed renderer never changes the
/// outcome of the operation producing an event.
#[derive(Clone, Debug)]
pub struct EventSink {
    sender: UnboundedSender<ProgressEvent>,
}

impl EventSink {
    pub fn new(sender: UnboundedSender<ProgressEvent>) -> Self {
        Self { sender }
    }

    pub fn emit(&self, event: ProgressEvent) {
        let _ = self.sender.send(event);
    }
}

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
    pub start_line: usize,
    pub before: Vec<(usize, String)>,
    pub after: Vec<(usize, String)>,
    pub old_text: String,
    pub new_text: String,
    pub omitted_before: bool,
    pub omitted_after: bool,
}

impl EditSnapshot {
    /// Capture context for an already verified match at a UTF-8 byte range.
    pub fn from_match(source: &str, range: Range<usize>, new_text: &str) -> Self {
        let old_text = &source[range.clone()];
        let start = source[..range.start]
            .bytes()
            .filter(|&byte| byte == b'\n')
            .count();
        let first = start.saturating_sub(2);
        let mut lines = source.lines().enumerate().skip(first);
        let own = |(index, line): (usize, &str)| (index + 1, line.to_owned());
        let before = lines.by_ref().take(start - first).map(own).collect();
        let mut rest = lines.skip(old_text.lines().count().max(1));
        let after = rest.by_ref().take(2).map(own).collect();

        Self {
            start_line: start + 1,
            before,
            after,
            old_text: old_text.to_owned(),
            new_text: new_text.to_owned(),
            omitted_before: first > 0,
            omitted_after: rest.next().is_some(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BashStatus {
    Exited(i32),
    Signaled,
    TimedOut { seconds: u64 },
}

#[derive(Clone, Debug)]
pub struct BashReport {
    pub status: BashStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BashStream {
    Stdout,
    Stderr,
}

#[derive(Clone, Debug)]
pub enum ToolCallUpdate {
    Name(String),
    Arguments(String),
}

/// Session metadata for the invocation heading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvocationSession {
    pub id: String,
    /// Whether this invocation created the session.
    pub created: bool,
}

/// Display metadata for a prompt whose sandbox has started successfully.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvocationHeading {
    pub workspace_root: PathBuf,
    pub session: Option<InvocationSession>,
    pub model: String,
    pub effort: Option<ReasoningEffort>,
    pub allow_writes: bool,
    pub ports: Vec<PortMapping>,
    pub remote_ports: Vec<RemotePortMapping>,
    pub prompt: String,
    pub attachment_paths: Vec<PathBuf>,
    pub mounts: Vec<BindMount>,
}

#[derive(Clone, Debug)]
pub enum ProgressEvent {
    InvocationHeading(Box<InvocationHeading>),
    CompletionCall,
    LlmRequestRetry {
        attempt: u64,
        delay: std::time::Duration,
        reason: String,
    },
    TextDelta(String),
    ToolCallDelta {
        internal_call_id: String,
        update: ToolCallUpdate,
    },
    FinalResponse(String),
    ToolCall {
        name: String,
        internal_call_id: String,
        args: String,
    },
    ToolExecutionStarted {
        name: String,
        internal_call_id: String,
        args: String,
    },
    ToolResult {
        name: String,
        internal_call_id: String,
        args: String,
        result: String,
        outcome: Outcome,
    },
    EditPreview(EditSnapshot),
    BashFinished(BashReport),
    /// A bounded output chunk from the sole active bash tool. Agent tool
    /// concurrency is fixed at one, so ToolCall/ToolResult bracket these
    /// chunks without another invocation identifier.
    BashOutput {
        stream: BashStream,
        bytes: Vec<u8>,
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
    Warning(String),
}

#[cfg(test)]
mod tests {
    use super::EditSnapshot;

    #[test]
    fn edit_snapshot_keeps_two_numbered_context_lines_on_each_side() {
        let source = "omitted\r\nα\r\n\r\nold\r\ntext\r\n\r\nβ\r\nomitted";
        let old = "old\r\ntext\r\n";
        let start = source.find(old).unwrap();
        let snapshot = EditSnapshot::from_match(source, start..start + old.len(), "new");

        assert_eq!(snapshot.start_line, 4);
        assert_eq!(snapshot.old_text, old);
        assert_eq!(snapshot.new_text, "new");
        assert_eq!(snapshot.before, [(2, "α".into()), (3, String::new())]);
        assert_eq!(snapshot.after, [(6, String::new()), (7, "β".into())]);
        assert!(snapshot.omitted_before && snapshot.omitted_after);
    }

    #[test]
    fn edit_snapshot_does_not_invent_context_at_file_boundaries() {
        let source = "first\nsecond\nlast";
        let first = EditSnapshot::from_match(source, 0..5, "new");
        assert!(first.before.is_empty());
        assert_eq!(first.after, [(2, "second".into()), (3, "last".into())]);
        assert!(!first.omitted_before && !first.omitted_after);

        let last = EditSnapshot::from_match(source, 13..source.len(), "new");
        assert_eq!(last.start_line, 3);
        assert_eq!(last.before, [(1, "first".into()), (2, "second".into())]);
        assert!(last.after.is_empty());
        assert!(!last.omitted_before && !last.omitted_after);
    }
}
