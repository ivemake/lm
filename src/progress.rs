use rig::tool::ToolResult;
use rig_agent::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, HookContext, InvalidToolCallAction,
    InvalidToolCallContext, ModelTurnAction, ModelTurnFinished, ObservationAction, StepEventKind,
    TextDelta, ToolCall, ToolCallAction, ToolResultAction, ToolResultEvent,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::event::{Outcome, ProgressEvent};

/// Copies borrowed Rig events into the progress queue. Tool implementations
/// emit richer execution metadata directly when they own the source data.
#[derive(Clone, Debug)]
pub struct Progress {
    sender: UnboundedSender<ProgressEvent>,
}

impl Progress {
    pub fn new(sender: UnboundedSender<ProgressEvent>) -> Self {
        Self { sender }
    }

    fn send(&self, event: ProgressEvent) {
        // A closed renderer must not change the outcome of the agent run.
        let _ = self.sender.send(event);
    }
}

impl AgentHook for Progress {
    async fn on_completion_call(
        &self,
        _: &HookContext,
        _: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        self.send(ProgressEvent::CompletionCall);
        CompletionCallAction::Continue
    }

    async fn on_text_delta(&self, _: &HookContext, event: TextDelta<'_>) -> ObservationAction {
        self.send(ProgressEvent::TextDelta(event.delta.to_owned()));
        ObservationAction::Continue
    }

    async fn on_model_turn_finished(
        &self,
        _: &HookContext,
        _: ModelTurnFinished<'_>,
    ) -> ModelTurnAction {
        self.send(ProgressEvent::ModelTurnFinished);
        ModelTurnAction::Continue
    }

    async fn on_tool_call(&self, _: &HookContext, event: ToolCall<'_>) -> ToolCallAction {
        self.send(ProgressEvent::ToolCall {
            name: event.tool_name.to_owned(),
            internal_call_id: event.internal_call_id.to_owned(),
            args: event.args.to_owned(),
            edit_snapshot: None,
        });
        ToolCallAction::Run
    }

    async fn on_tool_result(
        &self,
        _: &HookContext,
        event: ToolResultEvent<'_>,
    ) -> ToolResultAction {
        self.send(ProgressEvent::ToolResult {
            name: event.tool_name.to_owned(),
            internal_call_id: event.internal_call_id.to_owned(),
            args: event.args.to_owned(),
            result: event.presentation.render(),
            outcome: classify(event.raw_result),
        });
        ToolResultAction::Keep
    }

    async fn on_invalid_tool_call(
        &self,
        _: &HookContext,
        event: &InvalidToolCallContext,
    ) -> Option<InvalidToolCallAction> {
        self.send(ProgressEvent::InvalidToolCall {
            name: event.tool_name.clone(),
            args: event.args.clone(),
        });
        None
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

fn classify(result: &ToolResult) -> Outcome {
    if let Some(error) = result.error() {
        Outcome::Failure {
            kind: error.kind().as_str().to_owned(),
            message: error.message().to_owned(),
        }
    } else if result.is_refused() {
        Outcome::Denied
    } else if result.is_skipped() {
        Outcome::Skipped
    } else {
        Outcome::Success
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig::tool::{ToolExecutionError, ToolOutput};

    #[test]
    fn structured_tool_dispositions_remain_distinct() {
        assert_eq!(
            classify(&ToolResult::success(ToolOutput::text("done"))),
            Outcome::Success
        );
        assert_eq!(classify(&ToolResult::skipped("skip")), Outcome::Skipped);
        assert_eq!(
            classify(&ToolResult::failed(ToolExecutionError::refused("no"))),
            Outcome::Denied
        );
        assert_eq!(
            classify(&ToolResult::failed(ToolExecutionError::other("failed"))),
            Outcome::Failure {
                kind: "other".into(),
                message: "failed".into(),
            }
        );
    }
}
