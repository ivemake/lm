use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use lm_core::{EventSink, Outcome, ProgressEvent};
use rig::{message::ToolResultContent, tool::ToolResult};
use rig_agent::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, DispatchAction, DispatchEvent,
    HookContext, InvalidToolCallAction, InvalidToolCallContext, OutcomeAction, OutcomeEvent,
    StepEventKind,
};

#[derive(Clone, Debug, Default)]
pub(crate) struct ProgressCalls(Arc<Mutex<HashMap<String, String>>>);

impl ProgressCalls {
    pub(crate) fn remember(&self, call_id: impl ToString, progress_id: impl Into<String>) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(call_id.to_string(), progress_id.into());
    }

    fn progress_id(&self, call_id: impl ToString) -> String {
        let call_id = call_id.to_string();
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&call_id)
            .cloned()
            .unwrap_or(call_id)
    }
}

/// Copies borrowed Rig events into the progress queue. Tool implementations
/// emit richer execution metadata directly when they own the source data.
#[derive(Clone, Debug)]
pub struct ProgressHook {
    events: EventSink,
    calls: ProgressCalls,
}

impl ProgressHook {
    pub(crate) fn new(events: EventSink, calls: ProgressCalls) -> Self {
        Self { events, calls }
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

    async fn on_dispatch(&self, _: &HookContext, event: DispatchEvent<'_>) -> DispatchAction {
        if let (Some(name), Some(args), Some(call_id)) =
            (event.tool_name(), event.tool_args(), event.call_id)
        {
            self.emit(ProgressEvent::ToolExecutionStarted {
                name: name.to_owned(),
                internal_call_id: self.calls.progress_id(call_id),
                args: args.to_owned(),
            });
        }
        DispatchAction::Proceed
    }

    async fn on_outcome(&self, _: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        if let (Some(name), Some(args), Some(call_id), Some(result)) = (
            event.tool_name(),
            event.tool_args(),
            event.call_id,
            event.tool_result(),
        ) {
            self.emit(ProgressEvent::ToolResult {
                name: name.to_owned(),
                internal_call_id: self.calls.progress_id(call_id),
                args: args.to_owned(),
                result: match result.output().as_content() {
                    [
                        ToolResultContent::Text(description),
                        ToolResultContent::Image(_),
                    ] => description.text.clone(),
                    _ => result.output().render(),
                },
                outcome: classify(result),
            });
        }
        OutcomeAction::Proceed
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
            StepEventKind::CompletionDispatch | StepEventKind::ToolDispatch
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
