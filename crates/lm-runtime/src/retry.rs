//! Request-scoped retries. Failed streams are never exposed to the agent runner.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{
    budget::{ContextBudget, estimate, is_ambiguous_413},
    compaction::{Blocked, History, Summary, Targets},
    progress::ProgressCalls,
};
use futures::StreamExt;
use lm_core::{EventSink, ProgressEvent, ToolCallUpdate};
use rig::{
    completion::CompletionRequest,
    driver::DynModel,
    effect::{Answered, EffectKind, HandlerDescriptor, family},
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
    rolling: Mutex<Rolling>,
    recording: Option<crate::recording::Recording>,
}

#[derive(Default)]
struct Rolling {
    user: Option<usize>,
    summary: Option<Summary>,
}

impl RetryingModel {
    pub(crate) fn new(
        model: impl Into<DynModel<Completion>>,
        budget: ContextBudget,
        events: EventSink,
        calls: ProgressCalls,
        recording: Option<crate::recording::Recording>,
    ) -> Self {
        Self {
            inner: ErasedHandler::new(ModelAdapter::new("default", model)),
            budget,
            events,
            calls,
            rolling: Mutex::default(),
            recording,
        }
    }

    fn attempt_dispatch(dispatch: &Dispatch) -> Dispatch {
        let mut attempt = Dispatch::new(dispatch.id(), dispatch.is_stream());
        for scope in dispatch.scopes() {
            attempt = attempt.with_scope(scope);
        }
        attempt
    }

    async fn compact(
        &self,
        history: &History<'_>,
        previous: Option<&Summary>,
        targets: Targets,
        original_size: u64,
        required: bool,
        dispatch: &Dispatch,
    ) -> Result<(Summary, Arc<CompletionRequest>), Blocked> {
        let plan = history.prepare(previous, &self.budget, targets)?;
        // Retry the same summary input without recursively compacting it or
        // exposing its stream to the terminal.
        let kind = EffectKind::Completion {
            request: Arc::new(plan.request.clone()),
            stream: dispatch.is_stream(),
        };
        let mut backoff = Backoff::default();
        let answer = loop {
            match self
                .inner
                .handle(kind.clone(), Self::attempt_dispatch(dispatch))
                .await
                .into_outcome()
                .await
            {
                Ok(answer) => break answer,
                Err(error) if required && error.is_retryable() && !error.is_context_overflow() => {
                    backoff.wait(&self.events, &error).await;
                }
                Err(error) => return Err(Blocked::SummaryCall(error.http_status)),
            }
        };
        let Answered::Completion(response) = answer else {
            return Err(Blocked::SummaryReply);
        };
        history.finish(plan, &response, original_size, &self.budget)
    }

    async fn attempt(
        &self,
        request: Arc<CompletionRequest>,
        dispatch: &Dispatch,
    ) -> Result<Reply, Box<ErrorReport>> {
        let reply = self
            .inner
            .handle(
                EffectKind::Completion {
                    request,
                    stream: dispatch.is_stream(),
                },
                Self::attempt_dispatch(dispatch),
            )
            .await;
        if !dispatch.is_stream() {
            return reply
                .into_outcome()
                .await
                .map(|answer| Reply::Outcome(Ok(answer)))
                .map_err(Box::new);
        }
        let mut stream = reply.into_stream();
        let mut items = Vec::new();
        let mut completed = false;
        while let Some(item) = stream.next().await {
            let item = item?;
            self.progress(&item);
            completed |= matches!(item, Relayed::Done(_));
            items.push(Ok(item));
        }
        if !completed {
            return Err(Box::new(stream_truncated()));
        }
        Ok(Reply::Stream(Box::pin(futures::stream::iter(items))))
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
        let EffectKind::Completion { request: raw, .. } = kind else {
            return self.inner.handle(kind, dispatch).await;
        };
        let (user, mut summary) = {
            let mut rolling = self.rolling.lock().unwrap();
            // The first request ends in the invocation prompt. Rig appends
            // committed exchanges after that fixed slot on subsequent turns.
            let user = *rolling
                .user
                .get_or_insert(raw.chat_history.len().saturating_sub(1));
            (user, rolling.summary.clone())
        };
        let Some(history) = History::new(&raw, user) else {
            return Reply::Outcome(Err(ErrorReport::new(
                ErrorKind::Request,
                "cannot preserve the original prompt in the prepared request; start a new invocation",
            )));
        };
        let mut request = history.request(summary.as_ref());
        let mut size = estimate(&request);
        let (hard, soft) = self.budget.compaction_limits(request.max_tokens);
        let mut blocked = None;
        if size > soft {
            // If the request cannot be sent unchanged, the headroom is a
            // preference, not a reason to reject an otherwise valid rebuild.
            let required = size > hard;
            let targets = Targets::proactive(soft, if required { hard } else { soft });
            match self
                .compact(
                    &history,
                    summary.as_ref(),
                    targets,
                    size,
                    required,
                    &dispatch,
                )
                .await
            {
                Ok((next, rebuilt)) => {
                    summary = Some(next);
                    request = rebuilt;
                    size = estimate(&request);
                }
                Err(reason) => blocked = Some(reason),
            }
        }
        // A proactive compaction failure is fatal only if the existing
        // request cannot safely be sent (including its output reserve).
        if let Some(mut error) = self.budget.rejection_for_size(request.max_tokens, size) {
            if let Some(blocked) = blocked {
                error
                    .message
                    .push_str(&format!(" Could not compact: {blocked}."));
            }
            return Reply::Outcome(Err(error));
        }

        let mut backoff = Backoff::default();
        let mut recovered = false;
        loop {
            let error = match self.attempt(request.clone(), &dispatch).await {
                Ok(reply) => {
                    let mut rolling = self.rolling.lock().unwrap();
                    if let (Some(recording), Some(next)) = (&self.recording, &summary)
                        && let Some((end, text)) = history.update(rolling.summary.as_ref(), next)
                    {
                        recording.stage_compaction(end, text);
                    }
                    rolling.summary = summary;
                    return reply;
                }
                Err(error) => error,
            };
            if error.is_context_overflow() {
                let mut report = self.budget.provider_overflow(&error);
                if recovered {
                    report
                        .message
                        .push_str(" The compacted retry also exceeded the provider limit.");
                    return Reply::Outcome(Err(report));
                }
                if is_ambiguous_413(&error) {
                    return Reply::Outcome(Err(report));
                }
                match self
                    .compact(
                        &history,
                        summary.as_ref(),
                        Targets::recovery(soft, size),
                        size,
                        true,
                        &dispatch,
                    )
                    .await
                {
                    Ok((next, rebuilt)) => {
                        self.events.emit(ProgressEvent::LlmRequestRetry {
                            attempt: 1,
                            delay: Duration::ZERO,
                            reason: "context overflow; compacted history".into(),
                        });
                        recovered = true;
                        summary = Some(next);
                        request = rebuilt;
                    }
                    Err(blocked) => {
                        report
                            .message
                            .push_str(&format!(" Could not compact: {blocked}."));
                        return Reply::Outcome(Err(report));
                    }
                }
            } else if error.is_retryable() {
                backoff.wait(&self.events, &error).await;
            } else {
                return Reply::Outcome(Err(*error));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig::{
        completion::{Document, Message, ToolDefinition},
        effect::EffectId,
        error::ProviderError,
        message::{AssistantContent, ToolCall, ToolFunction, ToolName, ToolResultContent},
        test_utils::{MockCompletionModel, MockError, MockStreamEvent, MockTurn, sent_documents},
    };
    use std::num::NonZeroU32;

    fn http_error(status: reqwest::StatusCode) -> ProviderError {
        ProviderError::from_http_response(status, "test provider response")
    }

    #[tokio::test]
    async fn oversized_unary_request_never_reaches_provider() {
        let model = MockCompletionModel::from_turns([MockTurn::request_error("unexpected call")]);
        let (sender, _) = tokio::sync::mpsc::unbounded_channel();
        let handler = RetryingModel::new(
            model.clone(),
            ContextBudget::for_test(NonZeroU32::new(1)),
            EventSink::new(sender),
            ProgressCalls::default(),
            None,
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

    async fn send(
        handler: &RetryingModel,
        request: CompletionRequest,
        stream: bool,
    ) -> Result<Answered, Box<ErrorReport>> {
        handler
            .serve(
                EffectKind::Completion {
                    request: Arc::new(request),
                    stream,
                },
                Dispatch::new(EffectId::from_raw(1), stream),
            )
            .await
            .into_outcome()
            .await
            .map_err(Box::new)
    }

    fn handler(model: MockCompletionModel, limit: u32) -> RetryingModel {
        let (sender, _) = tokio::sync::mpsc::unbounded_channel();
        RetryingModel::new(
            model,
            ContextBudget::for_test(NonZeroU32::new(limit)),
            EventSink::new(sender),
            ProgressCalls::default(),
            None,
        )
    }

    fn request(old: &str) -> CompletionRequest {
        CompletionRequest::new("  original user request\nä  ")
            .message(Message::user(old))
            .preamble("agent instructions")
            .tool(Arc::new(ToolDefinition::new(
                ToolName::new("bash").unwrap(),
                "Run a command",
                serde_json::json!({"type": "object"}),
            )))
    }

    fn contains_user_content(request: &CompletionRequest, expected: &Message) -> bool {
        let Message::User { content: expected } = expected else {
            return false;
        };
        request
            .chat_history
            .iter()
            .any(|message| match message.as_ref() {
                Message::User { content } => {
                    content.windows(expected.len()).any(|part| part == expected)
                }
                _ => false,
            })
    }

    fn push_batch(request: &mut CompletionRequest, id: &str, result: String) {
        let call = ToolCall::from_wire(
            id,
            ToolFunction::new(
                ToolName::new("bash").unwrap(),
                serde_json::json!({"command": id}),
            ),
        );
        request.chat_history.extend([
            Arc::new(Message::from(AssistantContent::ToolCall(call.clone()))),
            Arc::new(Message::tool_results(vec![
                call.result(vec![ToolResultContent::text(result)]),
            ])),
        ]);
    }

    #[tokio::test]
    async fn oversized_summary_input_tries_an_earlier_cut_without_extra_calls() {
        let model = MockCompletionModel::from_turns([
            MockTurn::text("SUMMARY: summary of the oldest exchange"),
            MockTurn::text("answer"),
        ]);
        let limit = NonZeroU32::new(2_000);
        let budget = ContextBudget::for_test(limit);
        let handler = handler(model.clone(), limit.unwrap().get());
        let input = request(&format!("OLDEST{}", "x".repeat(5_600)))
            .message(Message::assistant("old response"))
            .message(Message::user("more recent question"))
            .message(Message::assistant(format!("RECENT{}", "y".repeat(3_400))));
        assert!(budget.rejection(&input).is_some());
        let original = input.chat_history.last().unwrap().clone();
        send(&handler, input, false).await.unwrap();

        let sent = model.requests();
        assert_eq!(sent.len(), 2);
        assert!(
            sent.iter()
                .all(|request| budget.rejection(request).is_none())
        );
        let transcript = serde_json::to_string(&sent[0].chat_history).unwrap();
        let rebuilt = serde_json::to_string(&sent[1].chat_history).unwrap();
        assert!(transcript.contains("OLDEST") && !transcript.contains("RECENT"));
        assert!(rebuilt.contains("RECENT") && !rebuilt.contains("OLDEST"));
        assert!(contains_user_content(&sent[1], &original));
        rig::conversation::pairing::validate(&sent[1].chat_history).unwrap();
    }

    #[tokio::test]
    async fn mandatory_compaction_can_plan_against_the_hard_limit() {
        let model = MockCompletionModel::from_turns([
            MockTurn::text("SUMMARY: summary of the old exchange"),
            MockTurn::text("answer"),
        ]);
        let handler = handler(model.clone(), 10_000);
        let input = CompletionRequest::new("p".repeat(38_400))
            .message(Message::user("x".repeat(5_600)))
            .message(Message::assistant("older response"))
            .preamble("agent instructions");
        let original = input.chat_history.last().unwrap().clone();
        let (hard, soft) = handler.budget.compaction_limits(input.max_tokens);
        assert!(estimate(&input) > hard);
        assert!(estimate(&CompletionRequest::new(original.as_ref().clone())) > soft);
        send(&handler, input, false).await.unwrap();

        let sent = model.requests();
        assert_eq!(sent.len(), 2);
        assert!(
            sent.iter()
                .all(|request| handler.budget.rejection(request).is_none())
        );
        assert!((soft + 1..=hard).contains(&estimate(&sent[1])));
        assert!(contains_user_content(&sent[1], &original));
    }

    #[tokio::test]
    async fn mandatory_compaction_tries_the_hard_limit_before_accepting_a_tiny_summary() {
        let model = MockCompletionModel::from_turns([
            MockTurn::text(format!("SUMMARY: {}", "s".repeat(840))),
            MockTurn::text("answer"),
        ]);
        let handler = handler(model.clone(), 10_000);
        let input = CompletionRequest::new("p".repeat(37_600))
            .message(Message::user("x".repeat(5_600)))
            .preamble("agent instructions");
        let (hard, soft) = handler.budget.compaction_limits(input.max_tokens);
        assert!(estimate(&input) > hard);
        send(&handler, input, false).await.unwrap();

        let sent = model.requests();
        assert_eq!(sent.len(), 2);
        let rebuilt = estimate(&sent[1]);
        let with_placeholder = rebuilt - 840 / 4;
        assert!((1..128).contains(&(soft - with_placeholder)));
        let allowance = sent[0].max_tokens.unwrap();
        assert!(allowance >= 128);
        assert!((soft + 1..=hard).contains(&(with_placeholder + allowance)));
        assert!((soft + 1..=hard).contains(&rebuilt));
    }

    #[tokio::test]
    async fn compaction_rolls_forward_using_only_newly_evicted_history() {
        let model = MockCompletionModel::from_turns([
            MockTurn::text("SUMMARY: first summary"),
            MockTurn::text("first turn"),
            MockTurn::text("second turn"),
            MockTurn::text("SUMMARY: updated summary"),
            MockTurn::text("third turn"),
            MockTurn::text("SUMMARY: rolled progress summary"),
            MockTurn::text("fourth turn"),
        ]);
        let handler = handler(model.clone(), 2_000);
        let mut input = request(&format!("OLD_PREFIX{}", "a".repeat(6_000))).document(Document {
            id: "project".into(),
            text: "project instructions".repeat(140),
            additional_props: Default::default(),
        });
        let original = input.chat_history.last().unwrap().clone();
        let documents = vec![(
            input.documents[0].id.clone(),
            input.documents[0].text.clone(),
        )];
        send(&handler, input.clone(), false).await.unwrap();
        push_batch(&mut input, "batch-one", "b".repeat(3_200));
        send(&handler, input.clone(), false).await.unwrap();
        push_batch(&mut input, "batch-two", "c".repeat(1_800));
        send(&handler, input.clone(), false).await.unwrap();
        push_batch(&mut input, "batch-three", "d".repeat(3_200));
        send(&handler, input, false).await.unwrap();

        let sent = model.requests();
        assert_eq!(sent.len(), 7);
        let rendered = |index: usize| serde_json::to_string(&sent[index].chat_history).unwrap();
        assert!(rendered(0).contains("OLD_PREFIX"));
        assert!(!rendered(0).contains("original user request"));
        assert!(sent[0].documents.is_empty() && sent[0].tools.is_empty());
        assert!(rendered(2).contains("first summary") && rendered(2).contains("batch-one"));
        assert!(rendered(3).contains("first summary") && rendered(3).contains("batch-one"));
        assert!(!rendered(3).contains("OLD_PREFIX") && !rendered(3).contains("batch-two"));
        assert!(rendered(4).contains("updated summary") && rendered(4).contains("batch-two"));
        assert!(!rendered(4).contains("batch-one"));
        assert_eq!(sent_documents(&sent[4]), documents);
        assert!(contains_user_content(&sent[4], &original));
        rig::conversation::pairing::validate(&sent[4].chat_history).unwrap();
        let update = sent[5].chat_history.last().unwrap().rag_text().unwrap();
        let (previous, current) = update.split_once("<current-request-progress>").unwrap();
        assert!(previous.contains("includes progress on the current request"));
        assert!(previous.contains("updated summary") && !previous.contains("batch-two"));
        assert!(current.contains("batch-two") && !current.contains("batch-three"));
        assert!(!update.contains("batch-one") && !update.contains("OLD_PREFIX"));
        assert!(
            rendered(6).contains("rolled progress summary") && rendered(6).contains("batch-three")
        );
        rig::conversation::pairing::validate(&sent[6].chat_history).unwrap();
    }

    #[tokio::test]
    async fn overflow_recovery_is_bounded_for_unary_and_streaming() {
        let body = "maximum context length exceeded: private provider echo";
        for stream in [false, true] {
            let model = if stream {
                let overflow = MockStreamEvent::Error(MockError::ProviderResponse(
                    rig::ProviderResponseError::new(reqwest::StatusCode::BAD_REQUEST, body),
                ));
                MockCompletionModel::from_stream_turns([
                    vec![MockStreamEvent::text("failed partial"), overflow.clone()],
                    vec![
                        MockStreamEvent::text("SUMMARY: summary"),
                        MockStreamEvent::final_response_with_total_tokens(0),
                    ],
                    vec![overflow],
                ])
            } else {
                let overflow =
                    MockTurn::provider_response_error(reqwest::StatusCode::BAD_REQUEST, body, "id");
                MockCompletionModel::from_turns([
                    overflow.clone(),
                    MockTurn::text("SUMMARY: summary"),
                    overflow,
                ])
            };
            let handler = handler(model.clone(), 4_000);
            let input = request(&format!("OLDEST{}", "x".repeat(3_600)))
                .message(Message::assistant(format!("RECENT{}", "y".repeat(2_200))));
            let error = send(&handler, input.clone(), stream).await.unwrap_err();
            assert!(error.message.contains("context limit"));
            assert!(!error.message.contains("private provider echo"));
            let sent = model.requests();
            assert_eq!(sent.len(), 3);
            let rejected = estimate(&sent[0]);
            let (_, soft) = handler.budget.compaction_limits(sent[0].max_tokens);
            let tighter = soft.min(rejected - (rejected / 10).clamp(1, 4_096));
            assert!(estimate(&sent[1]) <= tighter && estimate(&sent[2]) <= tighter);
            let summary = sent[1].chat_history.last().unwrap().rag_text().unwrap();
            assert!(summary.contains("OLDEST") && !summary.contains("RECENT"));
            let rebuilt = serde_json::to_string(&sent[2].chat_history).unwrap();
            assert!(rebuilt.contains("RECENT") && !rebuilt.contains("OLDEST"));
            assert!(contains_user_content(
                &sent[2],
                input.chat_history.last().unwrap()
            ));
        }
    }

    #[tokio::test]
    async fn overflow_recovery_can_shrink_by_less_than_the_preferred_margin() {
        let model = MockCompletionModel::from_turns([
            MockTurn::provider_response_error(
                reqwest::StatusCode::BAD_REQUEST,
                "maximum context length exceeded",
                "id",
            ),
            MockTurn::text("SUMMARY: earlier work completed"),
            MockTurn::text("answer"),
        ]);
        let handler = handler(model.clone(), 10_000);
        let input = CompletionRequest::new("task ".repeat(6_000))
            .message(Message::user("old ".repeat(500)))
            .message(Message::assistant("done ".repeat(130)))
            .preamble("instructions ".repeat(25));
        let prompt = input.chat_history.last().unwrap().clone();
        send(&handler, input, false).await.unwrap();

        let sent = model.requests();
        assert_eq!(sent.len(), 3);
        let rejected = estimate(&sent[0]);
        let preferred = rejected - rejected / 10;
        let rebuilt = estimate(&sent[2]);
        assert!(estimate(&sent[1]) <= preferred);
        assert!(preferred < rebuilt && rebuilt < rejected);
        assert_eq!(sent[2].chat_history.last(), Some(&prompt));
    }

    #[tokio::test]
    async fn overflow_recovery_does_not_send_a_summary_above_the_recovery_limit() {
        let model = MockCompletionModel::from_turns([MockTurn::provider_response_error(
            reqwest::StatusCode::BAD_REQUEST,
            "maximum context length exceeded",
            "id",
        )]);
        let handler = handler(model.clone(), 4_000);
        let error = send(&handler, request(&"x".repeat(6_000)), false)
            .await
            .unwrap_err();
        assert!(error.message.contains("recovery input limit"), "{error}");
        assert_eq!(model.request_count(), 1);
    }

    #[tokio::test]
    async fn can_recover_after_preflight_compaction_without_resending_the_old_prefix() {
        let model = MockCompletionModel::from_turns([
            MockTurn::text("SUMMARY: preflight summary"),
            MockTurn::provider_response_error(
                reqwest::StatusCode::BAD_REQUEST,
                "context length exceeded",
                "id",
            ),
            MockTurn::text("SUMMARY: recovery summary"),
            MockTurn::text("answer"),
        ]);
        let handler = handler(model.clone(), 2_000);
        let mut input =
            request(&format!("OLDEST_HISTORY{}", "x".repeat(6_000))).document(Document {
                id: "instructions".into(),
                text: "d".repeat(1_400),
                additional_props: Default::default(),
            });
        input.chat_history.insert(
            2,
            Arc::new(Message::assistant(format!(
                "RECENT_HISTORY{}",
                "y".repeat(1_400)
            ))),
        );
        send(&handler, input, false).await.unwrap();
        let sent = model.requests();
        assert_eq!(sent.len(), 4);
        let text = |at: usize| serde_json::to_string(&sent[at].chat_history).unwrap();
        assert!(text(0).contains("OLDEST_HISTORY") && !text(0).contains("RECENT_HISTORY"));
        assert!(text(2).contains("preflight summary") && text(2).contains("RECENT_HISTORY"));
        assert!(!text(2).contains("OLDEST_HISTORY"));
        assert!(estimate(&sent[3]) < estimate(&sent[1]));
    }

    #[tokio::test(start_paused = true)]
    async fn mandatory_summary_retries_transient_errors_without_replanning() {
        let model = MockCompletionModel::from_stream_turns([
            vec![MockStreamEvent::Error(MockError::ProviderResponse(
                rig::ProviderResponseError::new(reqwest::StatusCode::TOO_MANY_REQUESTS, "private"),
            ))],
            vec![
                MockStreamEvent::text("SUMMARY: summary"),
                MockStreamEvent::final_response_with_total_tokens(0),
            ],
            vec![
                MockStreamEvent::text("answer"),
                MockStreamEvent::final_response_with_total_tokens(0),
            ],
        ]);
        let handler = handler(model.clone(), 2_000);
        let input = request(&"x".repeat(6_000)).document(Document {
            id: "instructions".into(),
            text: "d".repeat(2_800),
            additional_props: Default::default(),
        });
        assert!(estimate(&input) > 2_000);
        send(&handler, input, true).await.unwrap();
        let sent = model.requests();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0].chat_history, sent[1].chat_history);
        assert!(sent[1].tools.is_empty() && !sent[2].tools.is_empty());
    }

    #[tokio::test]
    async fn permanent_summary_failure_reports_status_without_exposing_provider_body() {
        let model = MockCompletionModel::from_turns([MockTurn::provider_response_error(
            reqwest::StatusCode::UNAUTHORIZED,
            "private summary error",
            "id",
        )]);
        let handler = handler(model.clone(), 2_000);
        let input = request(&"x".repeat(6_000)).message(Message::assistant("y".repeat(3_000)));
        let error = send(&handler, input, false).await.unwrap_err();
        assert!(
            error.message.contains("summary request failed (HTTP 401)"),
            "{error}"
        );
        assert!(!error.message.contains("private summary error"));
        assert_eq!(model.request_count(), 1);
    }

    #[tokio::test]
    async fn failed_proactive_summary_falls_back_only_under_the_hard_limit() {
        for failure in [
            MockTurn::provider_response_error(
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                "private summary error",
                "id",
            ),
            MockTurn::text("I cannot summarize this."),
        ] {
            let model = MockCompletionModel::from_turns([failure, MockTurn::text("answer")]);
            let input = request(&"x".repeat(3_800)).document(Document {
                id: "instructions".into(),
                text: "d".repeat(1_200),
                additional_props: Default::default(),
            });
            let limit = u32::try_from(estimate(&input)).unwrap();
            let handler = handler(model.clone(), limit);
            send(&handler, input.clone(), false).await.unwrap();
            let sent = model.requests();
            assert_eq!(sent.len(), 2);
            assert!(contains_user_content(
                &sent[1],
                input.chat_history.last().unwrap()
            ));
            let forwarded = serde_json::to_string(&sent[1].chat_history).unwrap();
            assert!(forwarded.contains(&"x".repeat(3_800)));
            assert!(!forwarded.contains("generated summary"));
            assert!(handler.rolling.lock().unwrap().summary.is_none());
        }
    }

    #[tokio::test]
    async fn ambiguous_body_size_error_never_calls_the_summarizer() {
        let model = MockCompletionModel::from_turns([MockTurn::provider_response_error(
            reqwest::StatusCode::PAYLOAD_TOO_LARGE,
            "body size",
            "id",
        )]);
        let handler = handler(model.clone(), 4_000);
        let error = send(&handler, request(&"x".repeat(6_000)), false)
            .await
            .unwrap_err();
        assert!(error.message.contains("HTTP 413"));
        assert_eq!(model.request_count(), 1);
    }

    #[tokio::test]
    async fn oversized_summary_input_or_output_never_reaches_the_agent_provider_call() {
        let model = MockCompletionModel::from_turns([MockTurn::text(format!(
            "SUMMARY: {}",
            "z".repeat(9_000)
        ))]);
        let blocked = handler(model.clone(), 2_000);
        let error = send(&blocked, request(&"x".repeat(10_000)), false)
            .await
            .unwrap_err();
        assert!(
            error
                .message
                .contains("does not fit in one summary request")
        );
        assert_eq!(model.request_count(), 0);
        let blocked = handler(model.clone(), 2_000);
        let input = request(&"x".repeat(6_000)).document(Document {
            id: "instructions".into(),
            text: "d".repeat(2_800),
            additional_props: Default::default(),
        });
        let error = send(&blocked, input, false).await.unwrap_err();
        assert!(error.message.contains("rebuilt request did not fit"));
        assert_eq!(model.request_count(), 1);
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
