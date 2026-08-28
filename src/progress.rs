use rig::{
    agent::{AgentHook, Flow, HookContext, StepEvent, StepEventKind},
    completion::CompletionModel,
    tool::ToolOutcome,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    event::{EditSnapshot, Outcome, ProgressEvent},
    sandbox::SandboxTurn,
};

/// Copies borrowed Rig events into the progress queue. Edit calls also read
/// pre-edit context through the sandbox before the tool mutates the file.
#[derive(Clone, Debug)]
pub struct Progress {
    sender: UnboundedSender<ProgressEvent>,
    sandbox: SandboxTurn,
}

impl Progress {
    pub fn new(sender: UnboundedSender<ProgressEvent>, sandbox: SandboxTurn) -> Self {
        Self { sender, sandbox }
    }

    fn send(&self, event: ProgressEvent) {
        // The renderer may already have gone away after an interrupt or output
        // error. That must not change the outcome of the agent run.
        let _ = self.sender.send(event);
    }
}

impl<M: CompletionModel> AgentHook<M> for Progress {
    async fn on_event(&self, _context: &HookContext, event: StepEvent<'_, M>) -> Flow {
        match event {
            StepEvent::CompletionCall { .. } => self.send(ProgressEvent::CompletionCall),
            StepEvent::TextDelta { delta, .. } => {
                self.send(ProgressEvent::TextDelta(delta.to_owned()))
            }
            StepEvent::ModelTurnFinished { .. } => {
                self.send(ProgressEvent::ModelTurnFinished)
            }
            StepEvent::ToolCall {
                tool_name,
                internal_call_id,
                args,
                ..
            } => {
                let edit_snapshot = if tool_name == "edit" {
                    capture_edit_snapshot(&self.sandbox, args).await
                } else {
                    None
                };
                self.send(ProgressEvent::ToolCall {
                    name: tool_name.to_owned(),
                    internal_call_id: internal_call_id.to_owned(),
                    args: args.to_owned(),
                    edit_snapshot,
                });
            }
            StepEvent::ToolResult {
                tool_name,
                internal_call_id,
                args,
                result,
                outcome,
                ..
            } => self.send(ProgressEvent::ToolResult {
                name: tool_name.to_owned(),
                internal_call_id: internal_call_id.to_owned(),
                args: args.to_owned(),
                result: result.to_owned(),
                outcome: classify(outcome),
            }),
            StepEvent::InvalidToolCall(context) => self.send(ProgressEvent::InvalidToolCall {
                name: context.tool_name.clone(),
                args: context.args.clone(),
            }),
            _ => {}
        }
        Flow::cont()
    }

    fn observes(&self, kind: StepEventKind) -> bool {
        matches!(
            kind,
            StepEventKind::CompletionCall
                | StepEventKind::TextDelta
                | StepEventKind::ModelTurnFinished
                | StepEventKind::ToolCall
                | StepEventKind::ToolResult
                | StepEventKind::InvalidToolCall
        )
    }
}

async fn capture_edit_snapshot(sandbox: &SandboxTurn, args: &str) -> Option<EditSnapshot> {
    let value: serde_json::Value = serde_json::from_str(args).ok()?;
    let raw_path = value.get("path")?.as_str()?;
    let path = sandbox.resolve(raw_path).ok()?;
    let metadata = sandbox.stat(&path, true).await.ok()?;
    if !metadata.is_file || metadata.size > 32 * 1024 * 1024 {
        return None;
    }
    let bytes = sandbox
        .read_bytes_limited(&path, 32 * 1024 * 1024)
        .await
        .ok()?;
    let source = String::from_utf8(bytes).ok()?;
    EditSnapshot::from_source(args, &source)
}

fn classify(outcome: &ToolOutcome) -> Outcome {
    match outcome {
        ToolOutcome::Success => Outcome::Success,
        ToolOutcome::Error(failure) => Outcome::Failure {
            kind: failure.kind.as_str().to_owned(),
            message: failure.message.clone(),
        },
        ToolOutcome::Skipped => Outcome::Skipped,
        ToolOutcome::Denied => Outcome::Denied,
        _ => Outcome::Failure {
            kind: "unknown".to_owned(),
            message: "unknown tool outcome".to_owned(),
        },
    }
}
