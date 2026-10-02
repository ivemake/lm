//! Request-scoped retries. Failed streams are never exposed to the agent runner.
use std::{collections::HashMap, time::Duration};

use futures::StreamExt;
use rig::{
    completion::{
        CompletionError, CompletionModel, CompletionRequest, CompletionResponse,
        ProviderCapabilities,
    },
    message::AssistantContent,
    streaming::{
        MintKind, RawStreamingChoice, RawStreamingToolCall, StreamedAssistantContent,
        StreamingCompletionResponse, SyntheticIds, ToolCallDeltaContent, WireId,
    },
};
use tokio::sync::mpsc::UnboundedSender;

use crate::event::{ProgressEvent, ToolCallUpdate};

#[derive(Clone)]
pub(crate) struct RetryingModel<M> {
    inner: M,
    progress: UnboundedSender<ProgressEvent>,
}

impl<M> RetryingModel<M> {
    pub(crate) fn new(inner: M, progress: UnboundedSender<ProgressEvent>) -> Self {
        Self { inner, progress }
    }
}

#[derive(Default)]
struct Backoff {
    attempt: u64,
}

impl Backoff {
    async fn wait(&mut self, progress: &UnboundedSender<ProgressEvent>, error: &CompletionError) {
        let delay = Duration::from_secs((1_u64 << self.attempt.min(6)).min(60));
        self.attempt = self.attempt.saturating_add(1);
        // Do not print arbitrary provider bodies: they may contain credentials or prompts.
        let reason = match error {
            CompletionError::HttpError(_) => "HTTP request failed",
            CompletionError::RequestError(_) => "request construction failed",
            CompletionError::JsonError(_) | CompletionError::ResponseError(_) => {
                "invalid or incomplete response"
            }
            CompletionError::UrlError(_) => "invalid request URL",
            _ => "provider rejected the request",
        };
        let _ = progress.send(ProgressEvent::LlmRequestRetry {
            attempt: self.attempt,
            delay,
            reason: reason.to_owned(),
        });
        tokio::time::sleep(delay).await;
    }
}

impl<M: CompletionModel + 'static> CompletionModel for RetryingModel<M> {
    fn capabilities(&self) -> ProviderCapabilities {
        self.inner.capabilities()
    }

    async fn completion(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, CompletionError> {
        let mut backoff = Backoff::default();
        loop {
            match self.inner.completion(request.clone()).await {
                Ok(response) => return Ok(response),
                Err(error) => backoff.wait(&self.progress, &error).await,
            }
        }
    }

    async fn stream(
        &self,
        request: CompletionRequest,
    ) -> Result<StreamingCompletionResponse, CompletionError> {
        let mut backoff = Backoff::default();
        loop {
            match self.buffered_stream(request.clone()).await {
                Ok(response) => return Ok(response),
                Err(error) => backoff.wait(&self.progress, &error).await,
            }
        }
    }
}

impl<M: CompletionModel + 'static> RetryingModel<M> {
    async fn buffered_stream(
        &self,
        request: CompletionRequest,
    ) -> Result<StreamingCompletionResponse, CompletionError> {
        let mut response = self.inner.stream(request).await?;
        let provider = response.provider().to_owned();
        let mut call_ids = HashMap::new();
        let mut items = Vec::new();
        while let Some(item) = response.next().await {
            match item? {
                StreamedAssistantContent::Text(text) => {
                    let _ = self.progress.send(ProgressEvent::TextDelta(text.text));
                }
                StreamedAssistantContent::ToolCallDelta {
                    internal_call_id,
                    content,
                } => {
                    let update = match content {
                        ToolCallDeltaContent::Name(name) => ToolCallUpdate::Name(name),
                        ToolCallDeltaContent::Delta(delta) => ToolCallUpdate::Arguments(delta),
                    };
                    let _ = self.progress.send(ProgressEvent::ToolCallDelta {
                        internal_call_id,
                        update,
                    });
                }
                StreamedAssistantContent::ToolCall {
                    tool_call,
                    internal_call_id,
                } => {
                    let args = tool_call.function.arguments.to_string();
                    let _ = self.progress.send(ProgressEvent::ToolCall {
                        name: tool_call.function.name.clone(),
                        internal_call_id: internal_call_id.clone(),
                        args,
                    });
                    call_ids.insert(tool_call.id, internal_call_id);
                }
                StreamedAssistantContent::Unknown(value) => {
                    items.push(RawStreamingChoice::Unknown(value))
                }
                _ => {}
            }
        }
        let final_response = response.response.ok_or_else(|| {
            CompletionError::ResponseError("stream ended without a final response".into())
        })?;
        // Reconstruct from the aggregated choice, rather than text deltas, to retain
        // provider metadata, encrypted reasoning, and tool-call signatures.
        let mut ids = SyntheticIds::new(MintKind::Block);
        for content in response.choice {
            let id = ids.mint();
            match content {
                AssistantContent::Text(text) => {
                    items.push(RawStreamingChoice::TextStart {
                        id: id.clone(),
                        additional_params: text.additional_params,
                    });
                    items.push(RawStreamingChoice::Message(text.text));
                    items.push(RawStreamingChoice::TextEnd { id });
                }
                AssistantContent::ToolCall(call) => {
                    let (tool_id, call_id) = match call.provider {
                        Some(provider) => match provider.item_id {
                            Some(item_id) => (WireId::new(item_id), Some(provider.call_id)),
                            None => (WireId::new(provider.call_id), None),
                        },
                        None => (None, None),
                    };
                    items.push(RawStreamingChoice::ToolCall(RawStreamingToolCall {
                        internal_call_id: call_ids
                            .remove(&call.id)
                            .unwrap_or_else(|| call.id.to_string()),
                        id,
                        tool_id,
                        call_id,
                        name: call.function.name,
                        arguments: call.function.arguments,
                        signature: call.signature,
                        additional_params: call.additional_params,
                    }));
                }
                AssistantContent::Reasoning(reasoning) => {
                    items.push(RawStreamingChoice::ReasoningStart {
                        id: id.clone(),
                        provider_id: reasoning.id.clone().and_then(WireId::new),
                    });
                    items.push(RawStreamingChoice::ReasoningEnd {
                        id,
                        reasoning: Some(reasoning),
                        signature: None,
                        wire_sent: true,
                    });
                }
                _ => {
                    return Err(CompletionError::ResponseError(
                        "unsupported streaming content".into(),
                    ));
                }
            }
        }
        if let Some(id) = response.message_id {
            items.push(RawStreamingChoice::MessageId(id));
        }
        items.push(RawStreamingChoice::FinalResponse(final_response));
        Ok(StreamingCompletionResponse::stream(
            provider,
            Box::pin(futures::stream::iter(items.into_iter().map(Ok))),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig::{
        message::Message,
        test_utils::{MockCompletionModel, MockStreamEvent, MockTurn},
    };

    fn request() -> CompletionRequest {
        CompletionRequest {
            model: None,
            preamble: None,
            chat_history: vec![Message::user("hello")],
            documents: Vec::new(),
            tools: Vec::new(),
            temperature: None,
            max_tokens: None,
            tool_choice: None,
            additional_params: None,
            output_schema: None,
            record_telemetry_content: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retries_without_a_budget_and_preserves_metadata() {
        let mut turns = vec![vec![MockStreamEvent::error("secret provider body")]; 600];
        // Normal EOF without a final response must also be retried.
        turns.push(vec![MockStreamEvent::text("incomplete")]);
        turns.push(vec![
            MockStreamEvent::text_start("msg-1", Some(serde_json::json!({"source": "test"}))),
            MockStreamEvent::text("done"),
            MockStreamEvent::MessageId("message-1".into()),
            MockStreamEvent::final_response_with_total_tokens(42),
        ]);
        let inner = MockCompletionModel::from_stream_turns(turns);
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let model = RetryingModel::new(inner.clone(), sender);
        let mut response = model.stream(request()).await.unwrap();
        while let Some(item) = response.next().await {
            item.unwrap();
        }
        assert_eq!(inner.requests().len(), 602);
        assert_eq!(response.message_id.as_deref(), Some("message-1"));
        assert_eq!(response.usage().total_tokens, 42);
        let Some(AssistantContent::Text(text)) = response.choice.first() else {
            panic!("expected text")
        };
        assert_eq!(text.text, "done");
        assert_eq!(
            serde_json::to_value(&text.additional_params).unwrap(),
            serde_json::json!({"source": "test"})
        );
        let all_events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(
            all_events.iter().any(
                |event| matches!(event, ProgressEvent::TextDelta(text) if text == "incomplete")
            )
        );
        assert!(
            all_events
                .iter()
                .any(|event| matches!(event, ProgressEvent::TextDelta(text) if text == "done"))
        );
        let notices: Vec<_> = all_events
            .into_iter()
            .filter(|event| matches!(event, ProgressEvent::LlmRequestRetry { .. }))
            .collect();
        assert_eq!(notices.len(), 601);
        for (index, notice) in notices.into_iter().enumerate() {
            let ProgressEvent::LlmRequestRetry {
                attempt,
                delay,
                reason,
            } = notice
            else {
                panic!("expected retry")
            };
            assert_eq!(attempt, index as u64 + 1);
            assert_eq!(delay.as_secs(), (1_u64 << index.min(6)).min(60));
            assert!(!reason.contains("secret"));
        }
    }

    #[tokio::test]
    async fn buffering_preserves_reasoning_text_boundaries_and_tool_metadata() {
        use rig::message::ReasoningContent;
        let events = vec![
            MockStreamEvent::Reasoning {
                id: "rs_1".into(),
                content: ReasoningContent::Encrypted("opaque payload".into()),
            },
            MockStreamEvent::text_start("msg-1", Some(serde_json::json!({"phase": "commentary"}))),
            MockStreamEvent::text("first block"),
            MockStreamEvent::text_start(
                "msg-2",
                Some(serde_json::json!({"phase": "final_answer"})),
            ),
            MockStreamEvent::text("second block"),
            MockStreamEvent::ToolCall {
                id: "tool-1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "note.txt"}),
                call_id: Some("call-1".into()),
            },
            MockStreamEvent::final_response_with_total_tokens(12),
        ];
        let direct = MockCompletionModel::from_stream_turns([events.clone()]);
        let wrapped = MockCompletionModel::from_stream_turns([events]);
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut expected = direct.stream(request()).await.unwrap();
        while let Some(item) = expected.next().await {
            item.unwrap();
        }
        let mut actual = RetryingModel::new(wrapped, sender)
            .stream(request())
            .await
            .unwrap();
        while let Some(item) = actual.next().await {
            item.unwrap();
        }
        assert_eq!(actual.choice, expected.choice);
        assert_eq!(actual.usage(), expected.usage());
    }

    #[derive(Clone)]
    struct RawModel(Vec<RawStreamingChoice>);

    impl CompletionModel for RawModel {
        async fn completion(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, CompletionError> {
            Err(CompletionError::ResponseError("stream-only fixture".into()))
        }

        async fn stream(
            &self,
            _: CompletionRequest,
        ) -> Result<StreamingCompletionResponse, CompletionError> {
            Ok(StreamingCompletionResponse::stream(
                "openai",
                Box::pin(futures::stream::iter(self.0.clone().into_iter().map(Ok))),
            ))
        }

        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities::new().with_native_output_tool_composition(true)
        }
    }

    #[tokio::test]
    async fn replay_preserves_lifecycle_signatures_and_terminal_metadata() {
        use rig::{
            completion::{FinishReason, Usage},
            message::{Reasoning, ReasoningContent},
            streaming::StreamFinal,
        };
        let mut terminal =
            StreamFinal::new("openai", Usage::new()).with_finish_reason(FinishReason::ToolCalls);
        terminal.usage.total_tokens = 37;
        terminal.response_id = Some("resp_1".into());
        terminal.provider_request_id = Some("request_1".into());
        terminal.model = Some("test-model".into());
        terminal.raw = serde_json::json!({"provider_specific":"terminal-value"});
        let reasoning = Reasoning {
            id: Some("rs_1".into()),
            content: vec![
                ReasoningContent::Text {
                    text: "thinking".into(),
                    signature: Some("signed".into()),
                },
                ReasoningContent::Encrypted("encrypted".into()),
            ],
        };
        let call =
            RawStreamingToolCall::new("fc_1", "read".into(), serde_json::json!({"path":"file"}))
                .with_call_id("call_1".into())
                .with_signature(Some("tool-signature".into()))
                .with_additional_params(Some(serde_json::json!({"opaque":true})));
        let internal_id = call.internal_call_id.clone();
        let model = RawModel(vec![
            RawStreamingChoice::ReasoningStart {
                id: "rs_1".into(),
                provider_id: WireId::new("rs_1"),
            },
            RawStreamingChoice::ReasoningEnd {
                id: "rs_1".into(),
                reasoning: Some(reasoning),
                signature: None,
                wire_sent: true,
            },
            RawStreamingChoice::TextStart {
                id: "text-a".into(),
                additional_params: None,
            },
            RawStreamingChoice::Message("first".into()),
            RawStreamingChoice::TextEnd {
                id: "text-a".into(),
            },
            RawStreamingChoice::TextStart {
                id: "text-b".into(),
                additional_params: None,
            },
            RawStreamingChoice::Message("second".into()),
            RawStreamingChoice::TextEnd {
                id: "text-b".into(),
            },
            RawStreamingChoice::ToolCall(call),
            RawStreamingChoice::Unknown(serde_json::json!({"unmodeled":"payload"}).into()),
            RawStreamingChoice::MessageId("msg_1".into()),
            RawStreamingChoice::FinalResponse(terminal.clone()),
        ]);
        let mut expected = model.stream(request()).await.unwrap();
        while let Some(item) = expected.next().await {
            item.unwrap();
        }
        let (sender, _) = tokio::sync::mpsc::unbounded_channel();
        let wrapped = RetryingModel::new(model, sender);
        assert!(wrapped.capabilities().composes_native_output_with_tools);
        let mut actual = wrapped.stream(request()).await.unwrap();
        let mut seen_unknown = false;
        let mut seen_call = false;
        while let Some(item) = actual.next().await {
            match item.unwrap() {
                StreamedAssistantContent::ToolCall {
                    internal_call_id, ..
                } => {
                    assert_eq!(internal_call_id, internal_id);
                    seen_call = true;
                }
                StreamedAssistantContent::Unknown(value) => {
                    assert_eq!(value.value(), &serde_json::json!({"unmodeled":"payload"}));
                    seen_unknown = true;
                }
                _ => {}
            }
        }
        assert!(seen_call && seen_unknown);
        assert_eq!(actual.choice, expected.choice);
        assert_eq!(actual.choice.len(), 4);
        assert_eq!(actual.provider(), "openai");
        assert_eq!(actual.identity(), expected.identity());
        assert_eq!(
            serde_json::to_value(actual.response.unwrap()).unwrap(),
            serde_json::to_value(terminal).unwrap()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retries_non_streaming_requests() {
        let inner =
            MockCompletionModel::from_turns([MockTurn::error("failed"), MockTurn::text("done")]);
        let (sender, _events) = tokio::sync::mpsc::unbounded_channel();
        let model = RetryingModel::new(inner.clone(), sender);
        model.completion(request()).await.unwrap();
        assert_eq!(inner.requests().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_request_during_backoff_stops_retries() {
        // No scripted turn: stream creation itself fails, rather than an item.
        let inner = MockCompletionModel::from_stream_turns(Vec::<Vec<MockStreamEvent>>::new());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let model = RetryingModel::new(inner.clone(), sender);
        {
            let future = model.stream(request());
            tokio::pin!(future);
            tokio::select! {
                _ = &mut future => panic!("retries must not exhaust"),
                event = events.recv() => assert!(matches!(event, Some(ProgressEvent::LlmRequestRetry { .. }))),
            }
        }
        tokio::time::advance(Duration::from_secs(3600)).await;
        assert_eq!(inner.requests().len(), 1);
        assert!(events.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn closed_progress_receiver_does_not_abort_retries() {
        let inner = MockCompletionModel::from_stream_turns([
            vec![MockStreamEvent::error("failed")],
            vec![
                MockStreamEvent::text("done"),
                MockStreamEvent::final_response_with_total_tokens(0),
            ],
        ]);
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        drop(receiver);
        RetryingModel::new(inner, sender)
            .stream(request())
            .await
            .unwrap();
    }
}
