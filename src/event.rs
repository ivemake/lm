use tokio::sync::mpsc::UnboundedSender;

/// Fire-and-forget progress transport. A closed renderer never changes the
/// outcome of the operation producing an event.
#[derive(Clone, Debug)]
pub(crate) struct EventSink {
    sender: UnboundedSender<ProgressEvent>,
}

impl EventSink {
    pub(crate) fn new(sender: UnboundedSender<ProgressEvent>) -> Self {
        Self { sender }
    }

    pub(crate) fn emit(&self, event: ProgressEvent) {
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
    pub(crate) start_line: usize,
    pub(crate) before: Vec<(usize, String)>,
    pub(crate) after: Vec<(usize, String)>,
    pub(crate) old_text: String,
    pub(crate) new_text: String,
    pub(crate) omitted_before: bool,
    pub(crate) omitted_after: bool,
}

impl EditSnapshot {
    pub fn from_edit(source: &str, old_text: &str, new_text: &str) -> Option<Self> {
        let mut matches = source.match_indices(old_text);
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
            old_text: old_text.to_owned(),
            new_text: new_text.to_owned(),
            omitted_before: before_start > 0,
            omitted_after: after_end < lines.len(),
        })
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

#[derive(Clone, Debug)]
pub enum ProgressEvent {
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
