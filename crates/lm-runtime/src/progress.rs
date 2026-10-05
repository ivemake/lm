use crate::event::{EventSink, Outcome, ProgressEvent};
use rig::tool::ToolResult;
use rig_agent::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, HookContext, InvalidToolCallAction,
    InvalidToolCallContext, StepEventKind, ToolCall, ToolCallAction, ToolResultAction,
    ToolResultEvent,
};

/// Copies borrowed Rig events into the progress queue. Tool implementations
/// emit richer execution metadata directly when they own the source data.
#[derive(Clone, Debug)]
pub struct ProgressHook {
    events: EventSink,
}

impl ProgressHook {
    pub fn new(events: EventSink) -> Self {
        Self { events }
    }

    fn emit(&self, event: ProgressEvent) {
        self.events.emit(event);
    }
}

impl AgentHook for ProgressHook {
    async fn on_completion_call(
        &self,
        _: &HookContext,
        _: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        self.emit(ProgressEvent::CompletionCall);
        CompletionCallAction::Continue
    }

    async fn on_tool_call(&self, _: &HookContext, event: ToolCall<'_>) -> ToolCallAction {
        self.emit(ProgressEvent::ToolExecutionStarted {
            name: event.tool_name.to_owned(),
            internal_call_id: event.internal_call_id.to_owned(),
            args: event.args.to_owned(),
        });
        ToolCallAction::Run
    }

    async fn on_tool_result(
        &self,
        _: &HookContext,
        event: ToolResultEvent<'_>,
    ) -> ToolResultAction {
        self.emit(ProgressEvent::ToolResult {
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
        self.emit(ProgressEvent::InvalidToolCall {
            name: event.tool_name.clone(),
            args: event.args.clone(),
        });
        None
    }

    fn observes(&self, kind: StepEventKind) -> bool {
        matches!(
            kind,
            StepEventKind::CompletionCall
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
