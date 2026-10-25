//! Request-scoped retries. Failed streams are never exposed to the agent runner.
use std::time::Duration;

use crate::progress::ProgressCalls;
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
    events: EventSink,
    calls: ProgressCalls,
}

impl RetryingModel {
    pub(crate) fn new(
        model: impl Into<DynModel<Completion>>,
        events: EventSink,
        calls: ProgressCalls,
    ) -> Self {
        Self {
            inner: ErasedHandler::new(ModelAdapter::new("default", model)),
            events,
            calls,
        }
    }

    fn attempt_dispatch(dispatch: &Dispatch) -> Dispatch {
        let mut attempt = Dispatch::new(dispatch.id(), dispatch.is_stream());
        for scope in dispatch.scopes() {
            attempt = attempt.with_scope(scope);
        }
        if let Some(context) = dispatch.adapter_context() {
            attempt = attempt.with_adapter_context(context);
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
        // Do not print arbitrary provider bodies: they may contain credentials or prompts.
        let reason = match error.kind {
            ErrorKind::Http => "HTTP request failed",
            ErrorKind::Request => "request construction failed",
            ErrorKind::Json | ErrorKind::Response => "invalid or incomplete response",
            ErrorKind::Url => "invalid request URL",
            _ => "provider rejected the request",
        };
        events.emit(ProgressEvent::LlmRequestRetry {
            attempt: self.attempt,
            delay,
            reason: reason.to_owned(),
        });
        tokio::time::sleep(delay).await;
    }
}

impl Serve for RetryingModel {
    type Family = family::Completion;

    fn descriptor(&self) -> HandlerDescriptor {
        let mut descriptor = self.inner.descriptor();
        descriptor.layers.insert(0, "unbounded-retry".into());
        descriptor
    }

    fn check(&self, kind: &EffectKind) -> Vec<rig::completion::UnsupportedOption> {
        self.inner.check(kind)
    }

    async fn serve(&self, kind: EffectKind, dispatch: Dispatch) -> Reply {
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
                    Err(error) => backoff.wait(&self.events, &error).await,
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
            backoff.wait(&self.events, &error).await;
        }
    }
}
