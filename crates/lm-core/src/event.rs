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
        let lines: Vec<&str> = source.lines().collect();
        let start_line = source[..range.start]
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

        Self {
            start_line,
            before,
            after,
            old_text: old_text.to_owned(),
            new_text: new_text.to_owned(),
            omitted_before: before_start > 0,
            omitted_after: after_end < lines.len(),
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
