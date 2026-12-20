//! Request-scoped retries. Failed streams are never exposed to the agent runner.
use std::time::Duration;

use crate::{budget::ContextBudget, progress::ProgressCalls};
use futures::StreamExt;
use lm_core::{EventSink, ProgressEvent, ToolCallUpdate};
use rig::{
    driver::DynModel,
    effect::{EffectKind, HandlerDescriptor, family},
    error::{ErrorKind, ErrorReport},
    message::AssistantContent,
    operation::Completion,
    serve::{Dispatch, ErasedHandler, Reply, Serve, adapters::ModelAdapter, stream_truncated},
    streaming::{Item, Relayed, StreamEvent},
};

/// A completion handler that buffers each provider attempt and retries failures.
/// Only a complete stream is replayed to the agent, so an interrupted tool call
/// can never enter history or execute.
pub(crate) struct RetryingModel {
    inner: ErasedHandler,
    budget: ContextBudget,
    events: EventSink,
    calls: ProgressCalls,
}

impl RetryingModel {
    pub(crate) fn new(
        model: impl Into<DynModel<Completion>>,
        budget: ContextBudget,
        events: EventSink,
        calls: ProgressCalls,
    ) -> Self {
        Self {
            inner: ErasedHandler::new(ModelAdapter::new("default", model)),
            budget,
            events,
            calls,
        }
    }

    fn attempt_dispatch(dispatch: &Dispatch) -> Dispatch {
        let mut attempt = Dispatch::new(dispatch.id(), dispatch.is_stream());
        for scope in dispatch.scopes() {
            attempt = attempt.with_scope(scope);
        }
        attempt
    }

    fn progress(&self, item: &Relayed) {
        let Relayed::Item(Item::Event(event)) = item else {
            return;
        };
        match event {
            StreamEvent::Text { text, .. } => {
                self.events.emit(ProgressEvent::TextDelta(text.clone()));
            }
            StreamEvent::Start {
                part,
                name: Some(name),
                ..
            } => {
                self.events.emit(ProgressEvent::ToolCallDelta {
                    internal_call_id: part.index().to_string(),
                    update: ToolCallUpdate::Name(name.to_string()),
                });
            }
            StreamEvent::Arguments { part, json } => {
                self.events.emit(ProgressEvent::ToolCallDelta {
                    internal_call_id: part.index().to_string(),
                    update: ToolCallUpdate::Arguments(json.clone()),
                });
            }
            StreamEvent::End {
                part,
                content: AssistantContent::ToolCall(call),
            } => {
                let progress_id = part.index().to_string();
                self.calls.remember(&call.id, progress_id.clone());
                self.events.emit(ProgressEvent::ToolCall {
                    name: call.function.name.to_string(),
                    internal_call_id: progress_id,
                    args: call.function.arguments_value().to_string(),
                });
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct Backoff {
    attempt: u64,
}

impl Backoff {
    async fn wait(&mut self, events: &EventSink, error: &ErrorReport) {
        let delay = Duration::from_secs((1_u64 << self.attempt.min(6)).min(60));
        self.attempt = self.attempt.saturating_add(1);
        events.emit(ProgressEvent::LlmRequestRetry {
            attempt: self.attempt,
            delay,
            reason: retry_reason(error).to_owned(),
        });
        tokio::time::sleep(delay).await;
    }
}

fn retry_reason(error: &ErrorReport) -> &'static str {
    // Do not print arbitrary provider bodies: they may contain credentials or prompts.
    match error.http_status {
        Some(429) => "rate limited",
        Some(500..=599) => "temporary server error",
        Some(408 | 425) => "temporary HTTP error",
        _ => match error.kind {
            ErrorKind::Http => "network request failed",
            ErrorKind::Json | ErrorKind::Response => "incomplete provider response",
            _ => "temporary provider error",
        },
    }
}

impl Serve for RetryingModel {
    type Family = family::Completion;

    fn descriptor(&self) -> HandlerDescriptor {
        let mut descriptor = self.inner.descriptor();
        descriptor.layers.insert(0, "selective-retry".into());
        descriptor
    }

    fn check(&self, kind: &EffectKind) -> Vec<rig::completion::UnsupportedOption> {
        self.inner.check(kind)
    }

    async fn serve(&self, kind: EffectKind, dispatch: Dispatch) -> Reply {
        if let EffectKind::Completion { request, .. } = &kind
            && let Some(error) = self.budget.rejection(request)
        {
            return Reply::Outcome(Err(error));
        }

        let mut backoff = Backoff::default();
        if !dispatch.is_stream() {
            loop {
                let reply = self
                    .inner
                    .handle(kind.clone(), Self::attempt_dispatch(&dispatch))
                    .await
                    .into_outcome()
                    .await;
                match reply {
                    Ok(answer) => return Reply::Outcome(Ok(answer)),
                    Err(error) if error.is_context_overflow() => {
                        return Reply::Outcome(Err(self.budget.provider_overflow(&error)));
                    }
                    Err(error) if error.is_retryable() => backoff.wait(&self.events, &error).await,
                    Err(error) => return Reply::Outcome(Err(error)),
                }
            }
        }

        loop {
            let mut stream = self
                .inner
                .handle(kind.clone(), Self::attempt_dispatch(&dispatch))
                .await
                .into_stream();
            let mut items = Vec::new();
            let mut failure = None;
            let mut completed = false;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(item) => {
                        self.progress(&item);
                        completed |= matches!(item, Relayed::Done(_));
                        items.push(Ok(item));
                    }
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            if completed && failure.is_none() {
                return Reply::Stream(Box::pin(futures::stream::iter(items)));
            }
            let error = failure.unwrap_or_else(stream_truncated);
            if error.is_context_overflow() {
                return Reply::Outcome(Err(self.budget.provider_overflow(&error)));
            }
            if error.is_retryable() {
                backoff.wait(&self.events, &error).await;
            } else {
                // Keep failed attempts out of agent history even when the provider
                // emitted partial content before reporting a permanent error.
                return Reply::Stream(Box::pin(futures::stream::once(async { Err(error) })));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig::error::ProviderError;

    fn http_error(status: reqwest::StatusCode) -> ProviderError {
        ProviderError::from_http_response(status, "test provider response")
    }

    #[tokio::test]
    async fn oversized_unary_request_never_reaches_provider() {
        use rig::{
            completion::CompletionRequest,
            effect::EffectId,
            test_utils::{MockCompletionModel, MockTurn},
        };
        use std::{num::NonZeroU32, sync::Arc};

        let model = MockCompletionModel::from_turns([MockTurn::request_error("unexpected call")]);
        let (sender, _) = tokio::sync::mpsc::unbounded_channel();
        let handler = RetryingModel::new(
            model.clone(),
            ContextBudget::for_test(NonZeroU32::new(1)),
            EventSink::new(sender),
            ProgressCalls::default(),
        );
        let outcome = handler
            .serve(
                EffectKind::Completion {
                    request: Arc::new(CompletionRequest::new("hello")),
                    stream: false,
                },
                Dispatch::new(EffectId::from_raw(1), false),
            )
            .await
            .into_outcome()
            .await;
        let error = outcome.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Request);
        assert!(error.message.contains("context budget exceeded"));
        assert_eq!(model.request_count(), 0);
    }

    #[test]
    fn follows_rig_http_retry_policy() {
        for status in [
            reqwest::StatusCode::REQUEST_TIMEOUT,
            reqwest::StatusCode::TOO_EARLY,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(http_error(status).is_retryable(), "{status} should retry");
        }

        for status in [
            reqwest::StatusCode::BAD_REQUEST,
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::NOT_FOUND,
            reqwest::StatusCode::CONFLICT,
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        ] {
            assert!(
                !http_error(status).is_retryable(),
                "{status} should fail immediately"
            );
        }
    }

    #[test]
    fn retry_reasons_are_safe_structured_categories() {
        for (status, expected) in [
            (reqwest::StatusCode::TOO_MANY_REQUESTS, "rate limited"),
            (
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                "temporary server error",
            ),
            (reqwest::StatusCode::REQUEST_TIMEOUT, "temporary HTTP error"),
        ] {
            let error = http_error(status);
            assert_eq!(retry_reason(&error.report()), expected);
        }
    }
}
