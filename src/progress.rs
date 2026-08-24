use std::{path::PathBuf, sync::Arc};

use rig::{
    agent::{AgentHook, Flow, HookContext, StepEvent, StepEventKind},
    completion::CompletionModel,
    tool::ToolOutcome,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::ui::{EditSnapshot, Outcome, UiEvent};

/// A lightweight hook that copies borrowed Rig events into the UI event queue.
/// Sending is synchronous and unbounded so it never delays model streaming.
#[derive(Clone, Debug)]
pub struct Progress {
    sender: UnboundedSender<UiEvent>,
    cwd: Arc<PathBuf>,
}

impl Progress {
    pub fn new(sender: UnboundedSender<UiEvent>, cwd: PathBuf) -> Self {
        Self {
            sender,
            cwd: Arc::new(cwd),
        }
    }

    fn send(&self, event: UiEvent) {
        // The renderer may already have gone away after an interrupt or output
        // error. That must not change the outcome of the agent run.
        let _ = self.sender.send(event);
    }
}

impl<M: CompletionModel> AgentHook<M> for Progress {
    async fn on_event(&self, _context: &HookContext, event: StepEvent<'_, M>) -> Flow {
        match event {
            StepEvent::CompletionCall { .. } => self.send(UiEvent::CompletionCall),
            StepEvent::TextDelta { delta, .. } => self.send(UiEvent::TextDelta(delta.to_owned())),
            StepEvent::ModelTurnFinished { .. } => self.send(UiEvent::ModelTurnFinished),
            StepEvent::ToolCall {
                tool_name,
                internal_call_id,
                args,
                ..
            } => {
                let edit_snapshot = (tool_name == "edit")
                    .then(|| EditSnapshot::capture(&self.cwd, args))
                    .flatten();
                self.send(UiEvent::ToolCall {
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
            } => self.send(UiEvent::ToolResult {
                name: tool_name.to_owned(),
                internal_call_id: internal_call_id.to_owned(),
                args: args.to_owned(),
                result: result.to_owned(),
                outcome: classify(outcome),
            }),
            StepEvent::InvalidToolCall(context) => self.send(UiEvent::InvalidToolCall {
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
