//! Durable session history is separate from fire-and-forget terminal progress.
use std::sync::{Arc, Mutex};

use lm_core::{Error, Result};
use lm_state::session::{FailureCategory, SessionWriter, ToolOutcome};
use rig::{
    conversation::pairing,
    effect::EffectFamily,
    error::ErrorKind,
    message::{Message, ToolResult},
};
use rig_agent::agent::{
    AgentHook, CompletionCallEvent, DispatchAction, DispatchEvent, HookAction, HookContext,
    ModelTurnFinished, OutcomeAction, OutcomeEvent, RequestPatch, RetryRequest, RunSettled,
    SettledOutcome, StepEventKind,
};

use crate::agent::AgentOutcome;

#[derive(Clone)]
pub(crate) struct Recording(Arc<Mutex<State>>);

struct State {
    writer: SessionWriter,
    input_len: usize,
    recorded: usize,
    pending_compaction: Option<(usize, String)>,
    /// Rig can close an unfinished batch with synthetic results on an error.
    /// The direct stream only projects results from batches it actually committed.
    committed_results: Vec<ToolResult>,
    error: Option<Error>,
}

const STOP: &str = "could not record the session";

impl Recording {
    pub(crate) fn new(writer: SessionWriter, input_len: usize) -> Self {
        Self(Arc::new(Mutex::new(State {
            writer,
            input_len,
            recorded: 1,
            pending_compaction: None,
            committed_results: Vec::new(),
            error: None,
        })))
    }

    fn write(&self, write: impl FnOnce(&mut State) -> Result<()>) -> bool {
        // Synchronous by design: Rig must not proceed, even if its stream is
        // dropped on cancellation, until this write has finished or failed.
        let mut state = self.0.lock().unwrap();
        if state.error.is_none() {
            state.error = write(&mut state).err();
        }
        state.error.is_none()
    }

    pub(crate) fn stage_compaction(&self, prefix_len: usize, summary: String) {
        self.0.lock().unwrap().pending_compaction = Some((prefix_len, summary));
    }

    pub(crate) fn observe_commit(&self, result: ToolResult) {
        self.0.lock().unwrap().committed_results.push(result);
    }

    pub(crate) fn finish(&self, result: &Result<AgentOutcome>) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        if let Some(error) = state.error.take() {
            return Err(error);
        }
        match result {
            Ok(outcome) => {
                let remaining = outcome
                    .messages
                    .get(state.recorded..)
                    .ok_or_else(|| Error::Agent("Rig shortened the recorded transcript".into()))?;
                state.writer.complete(remaining, outcome.output.clone())
            }
            Err(Error::Interrupted) => state.writer.interrupt(),
            Err(error) => state.writer.fail(match error {
                Error::Sandbox(_) => FailureCategory::Sandbox,
                _ => FailureCategory::ModelOrAgent,
            }),
        }
    }
}

impl State {
    fn checkpoint(&mut self, history: &[Arc<Message>], prompt: &Message) -> Result<()> {
        // Rig splits the last committed message off as the pending prompt.
        let len = history.len() + 1;
        if len < self.recorded {
            return Err(Error::Agent("Rig shortened the recorded transcript".into()));
        }
        if self.recorded < len {
            let new_messages = history[self.recorded..].iter().map(Arc::as_ref);
            self.writer
                .record_checkpoint(new_messages.chain([prompt]))?;
            self.recorded = len;
        }
        self.committed_results.clear();
        Ok(())
    }
}

impl AgentHook for Recording {
    async fn on_completion_call(
        &self,
        _: &HookContext,
        event: CompletionCallEvent<'_>,
    ) -> HookAction<RequestPatch> {
        if self.write(|state| {
            let history = event
                .history
                .get(state.input_len..)
                .ok_or_else(|| Error::Agent("Rig shortened the input history".into()))?;
            if event.turn == 1 {
                // The initial prompt already lives in InvocationStarted.
                return Ok(());
            }
            state.checkpoint(history, event.prompt)
        }) {
            HookAction::Continue
        } else {
            HookAction::stop(STOP)
        }
    }

    async fn on_model_turn_finished(
        &self,
        _: &HookContext,
        _: ModelTurnFinished<'_>,
    ) -> HookAction<RetryRequest> {
        // The completion-call hook checkpointed this request's input, but
        // only a usable response confirms that the provider accepted it.
        if self.write(|state| {
            state.writer.mark_checkpoint_accepted()?;
            if let Some((end, summary)) = state.pending_compaction.take() {
                state.writer.record_compaction(end, summary)?;
            }
            Ok(())
        }) {
            HookAction::Continue
        } else {
            HookAction::stop(STOP)
        }
    }

    async fn on_dispatch(&self, _: &HookContext, event: DispatchEvent<'_>) -> DispatchAction {
        let Some(name) = event.tool_name() else {
            return DispatchAction::Proceed;
        };
        if self.write(|state| {
            let (Some(call_id), Some(args)) = (event.call_id, event.tool_args()) else {
                return Err(Error::Agent(
                    "tool dispatch is missing its identity or arguments".into(),
                ));
            };
            let args = serde_json::from_str(args).map_err(|error| {
                Error::Agent(format!("decode dispatched tool arguments: {error}"))
            })?;
            state.writer.record_tool_intent(
                event.id.as_u64(),
                event.turn,
                call_id.to_string(),
                name.into(),
                args,
            )
        }) {
            DispatchAction::Proceed
        } else {
            DispatchAction::stop(STOP)
        }
    }

    async fn on_outcome(&self, _: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        if event.call_id.is_none() {
            return OutcomeAction::Proceed;
        }
        let outcome = match event.tool_result() {
            Some(result) if result.is_skipped() => ToolOutcome::Skipped,
            Some(result) if result.is_refused() => ToolOutcome::Denied,
            Some(result) if result.error().is_some() => ToolOutcome::Failure,
            Some(_) => ToolOutcome::Success,
            None => match event.outcome {
                // An aborted handler may not know whether side effects landed.
                Err(report) if report.kind == ErrorKind::Cancelled => {
                    return OutcomeAction::Proceed;
                }
                Err(report) if report.kind == ErrorKind::Denied => ToolOutcome::Denied,
                _ => ToolOutcome::Failure,
            },
        };
        if self.write(|state| state.writer.record_tool_outcome(event.id.as_u64(), outcome)) {
            OutcomeAction::Proceed
        } else {
            OutcomeAction::stop(STOP)
        }
    }

    async fn on_run_settled(&self, _: &HookContext, event: RunSettled<'_>) {
        if let (SettledOutcome::Error(_), Some(messages)) = (event.outcome, event.messages) {
            self.write(|state| {
                let mut projected = state.committed_results.iter();
                let messages = messages.get(state.recorded..).unwrap_or_default();
                let end = messages
                    .iter()
                    .take_while(|message| {
                        message
                            .results()
                            .all(|result| projected.next() == Some(result))
                    })
                    .count();
                let mut checkpoint = &messages[..end];
                // If we stopped at a synthetic result, also omit the unfinished
                // tool batch. Its durable intents and outcomes stay in the log.
                if !pairing::pending_calls(checkpoint).is_empty()
                    && let Some(start) = checkpoint
                        .iter()
                        .rposition(|m| matches!(m.as_ref(), Message::Assistant(_)))
                {
                    checkpoint = &checkpoint[..start];
                }
                state
                    .writer
                    .record_checkpoint(checkpoint.iter().map(Arc::as_ref))
            });
        }
    }

    fn observes(&self, kind: StepEventKind) -> bool {
        matches!(
            kind,
            StepEventKind::Dispatch(EffectFamily::Tool) | StepEventKind::RunSettled
        )
    }
}
