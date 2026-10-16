use std::path::Path;

use futures::StreamExt;
use rig::{
    client::{CompletionClient, ProviderClient},
    completion::{CompletionModel, Message},
    providers::{chatgpt, openai},
};
use rig_agent::{
    agent::{AgentBuilder, MultiTurnStreamItem},
    tool::server::ToolServer,
};

use crate::{
    cancellation::Cancellation,
    cli::{PortMapping, ReasoningEffort, RemotePortMapping},
    config::{EffectiveSandboxConfig, Provider},
    error::{Error, Result},
    event::{EventSink, ProgressEvent},
    history::StoredHistory,
    progress::ProgressHook,
    sandbox::SandboxTurn,
    tools,
};

const MAX_TURNS: usize = 512;
const PREAMBLE: &str = r#"You are a coding agent. Work autonomously until the user's request is resolved or you are blocked. Inspect relevant files before making changes, follow repository-local instructions and conventions, and make precise edits. Do not overwrite or revert unrelated user changes. Verify your work when practical. Keep your final answer concise and state what you completed or what prevented completion."#;

const READONLY_NOTICE: &str = "The workspace mounted at `/workspace` is read-only for this invocation. You may inspect it, but cannot create, modify, rename, or delete files on that mount. Do not attempt to bypass this restriction. Use writable locations such as `/tmp` for scratch files; those files disappear when the sandbox stops. If the task requires workspace changes, explain the limitation and provide a proposed patch or plan instead.";

fn preamble(allow_writes: bool) -> String {
    if !allow_writes {
        format!("{PREAMBLE}\n\n{READONLY_NOTICE}")
    } else {
        PREAMBLE.to_owned()
    }
}

pub struct AgentRequest<'a> {
    pub provider: Provider,
    pub model: &'a str,
    pub workspace_root: &'a Path,
    pub cwd: &'a Path,
    pub sandbox: &'a EffectiveSandboxConfig,
    pub effort: Option<ReasoningEffort>,
    pub allow_writes: bool,
    pub ports: &'a [PortMapping],
    pub remote_ports: &'a [RemotePortMapping],
    pub history: StoredHistory,
    pub project_prompt: Option<&'a str>,
    pub prompt: &'a str,
    pub events: EventSink,
    pub cancellation: Cancellation,
}

#[derive(Debug)]
pub struct AgentOutcome {
    pub output: String,
    pub messages: StoredHistory,
}

struct InvocationPrompt<'a> {
    history: Vec<Message>,
    project: Option<&'a str>,
    user: &'a str,
}

/// Own one complete agent invocation, including sandbox cancellation and
/// shutdown. Every exit after sandbox creation passes through cleanup.
pub async fn run(request: AgentRequest<'_>) -> Result<AgentOutcome> {
    let history = request.history.decode()?;
    let sandbox = tokio::select! {
        result = SandboxTurn::start_with_forwards(request.sandbox, request.workspace_root, request.cwd, request.allow_writes, request.ports, request.remote_ports) => result?,
        _ = request.cancellation.cancelled() => return Err(Error::Interrupted),
    };

    let future = run_provider(
        request.provider,
        request.model,
        sandbox.clone(),
        request.effort,
        InvocationPrompt {
            history,
            project: request.project_prompt,
            user: request.prompt,
        },
        request.events.clone(),
    );
    tokio::pin!(future);

    let result = tokio::select! {
        result = &mut future => result,
        _ = request.cancellation.cancelled() => {
            sandbox.cancel_active().await;
            Err(Error::Interrupted)
        }
    };

    if let Err(error) = sandbox.shutdown().await {
        request.events.emit(ProgressEvent::Warning(format!(
            "failed to clean up sandbox: {error}"
        )));
    }
    result
}

async fn run_provider(
    provider: Provider,
    model_name: &str,
    sandbox: SandboxTurn,
    effort: Option<ReasoningEffort>,
    prompt: InvocationPrompt<'_>,
    events: EventSink,
) -> Result<AgentOutcome> {
    let InvocationPrompt {
        history,
        project,
        user,
    } = prompt;
    match provider {
        Provider::Openai => {
            let client = openai::Client::from_env()
                .map_err(|error| Error::Agent(format!("configure OpenAI: {error}")))?;
            run_with_model(
                client.completion_model(model_name),
                sandbox,
                effort,
                history,
                project,
                user,
                events,
            )
            .await
        }
        Provider::Codex => {
            let access = crate::oauth::access().await?;
            let client = chatgpt::Client::builder()
                .api_key(chatgpt::ChatGPTAuth::AccessToken {
                    access_token: access.access_token,
                    account_id: access.account_id,
                })
                .originator("lm")
                .user_agent(format!("lm/{}", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|error| Error::Agent(format!("configure Codex: {error}")))?;
            run_with_model(
                client.completion_model(model_name),
                sandbox,
                effort,
                history,
                project,
                user,
                events,
            )
            .await
        }
    }
}

async fn run_with_model<M>(
    model: M,
    sandbox: SandboxTurn,
    effort: Option<ReasoningEffort>,
    history: Vec<Message>,
    project_prompt: Option<&str>,
    prompt: &str,
    events: EventSink,
) -> Result<AgentOutcome>
where
    M: CompletionModel + 'static,
{
    let model = crate::retry::RetryingModel::new(model, events.clone());
    let tool_server = ToolServer::new().run();
    tool_server
        .append_toolset(tools::default_tools(sandbox.clone(), events.clone()))
        .await;
    let mut builder = AgentBuilder::new(model)
        .name("lm")
        .preamble(&preamble(sandbox.allow_writes()))
        .tool_server_handle(tool_server)
        .default_max_turns(MAX_TURNS)
        .add_hook(ProgressHook::new(events.clone()));
    if let Some(project_prompt) = project_prompt {
        builder = builder.context(project_prompt);
    }
    if let Some(effort) = effort {
        builder = builder.additional_params(serde_json::json!({
            "reasoning": { "effort": effort.as_str() }
        }));
    }
    let agent = builder.build();
    let mut stream = agent
        .runner(prompt)
        .history(history)
        .max_turns(MAX_TURNS)
        .tool_concurrency(1)
        .stream()
        .await;

    let response = loop {
        match stream.next().await {
            Some(Ok(MultiTurnStreamItem::FinalResponse(response))) => {
                events.emit(ProgressEvent::FinalResponse(response.output.clone()));
                break response;
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(Error::Agent(error.to_string())),
            None => return Err(Error::Agent("stream ended without a final response".into())),
        }
    };

    Ok(AgentOutcome {
        output: response.output,
        messages: StoredHistory::encode(response.messages.unwrap_or_default())?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig::test_utils::{MockCompletionModel, MockStreamEvent};

    #[test]
    fn workspace_notice_matches_write_permission() {
        assert!(preamble(false).contains(READONLY_NOTICE));
        assert_eq!(preamble(true), PREAMBLE);
    }

    #[tokio::test(start_paused = true)]
    async fn executes_a_tool_and_returns_new_history() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("note.txt"), "hello from the tool").unwrap();
        let model = MockCompletionModel::from_stream_turns([
            vec![MockStreamEvent::error("initial request failed")],
            vec![
                MockStreamEvent::text("discard this incomplete response"),
                MockStreamEvent::tool_call(
                    "failed-call",
                    "read",
                    serde_json::json!({"path": "note.txt"}),
                ),
                MockStreamEvent::error("stream disconnected"),
            ],
            vec![
                MockStreamEvent::text("I'll read the note first.\n"),
                MockStreamEvent::tool_call_name_delta("call-1", "read"),
                MockStreamEvent::tool_call_arguments_delta("call-1", r#"{"path":"note.txt"}"#),
                MockStreamEvent::tool_call(
                    "call-1",
                    "read",
                    serde_json::json!({ "path": "note.txt" }),
                ),
                MockStreamEvent::final_response_with_total_tokens(0),
            ],
            vec![MockStreamEvent::error("mid-run request failed")],
            vec![
                MockStreamEvent::text("I read the note."),
                MockStreamEvent::final_response_with_total_tokens(0),
            ],
        ]);
        let request_log = model.clone();
        let (progress, mut events) = tokio::sync::mpsc::unbounded_channel();
        let outcome = run_with_model(
            model,
            SandboxTurn::for_test(temp.path()),
            Some(ReasoningEffort::High),
            Vec::new(),
            Some("Follow the repository rules."),
            "Read the note",
            EventSink::new(progress),
        )
        .await
        .unwrap();
        assert_eq!(outcome.output, "I read the note.");
        assert!(
            request_log
                .requests()
                .iter()
                .all(|request| request.additional_params
                    == Some(serde_json::json!({"reasoning": {"effort": "high"}})))
        );
        let requests = request_log.requests();
        assert_eq!(requests.len(), 5);
        let serialized: Vec<_> = requests
            .iter()
            .map(|request| serde_json::to_value(request).unwrap())
            .collect();
        assert_eq!(serialized[0], serialized[1]);
        assert_eq!(serialized[1], serialized[2]);
        assert_eq!(serialized[3], serialized[4]);
        assert!(request_log.requests().iter().all(|request| {
            request.chat_history.first() == Some(&Message::system(preamble(false)))
        }));
        assert!(requests.iter().all(|request| {
            request.documents.len() == 1
                && request.documents[0].text == "Follow the repository rules."
                && matches!(request.normalized_documents(), Some(Message::User { .. }))
        }));
        assert!(!preamble(false).contains("Follow the repository rules."));
        assert!(!outcome.messages.values().is_empty());
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ProgressEvent::ToolResult { .. }))
                .count(),
            1
        );
        assert!(events.iter().any(
            |event| matches!(event, ProgressEvent::TextDelta(text) if text.contains("discard"))
        ));
        assert!(events.iter().any(
            |event| matches!(event, ProgressEvent::FinalResponse(text) if text == "I read the note.")
        ));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ProgressEvent::ToolExecutionStarted { .. }))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ProgressEvent::ToolCall { .. }))
                .count(),
            2
        );
        let delays: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ProgressEvent::LlmRequestRetry { delay, .. } => Some(delay.as_secs()),
                _ => None,
            })
            .collect();
        assert_eq!(delays, [1, 2, 1]);
        let stored_messages = serde_json::to_string(&outcome.messages.values()).unwrap();
        assert!(!stored_messages.contains("failed-call"));
        assert!(!stored_messages.contains("Follow the repository rules."));
    }

    #[tokio::test]
    async fn resumes_legacy_history_without_persisting_it_twice() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let mut stored = StoredHistory::from_values(
            serde_json::from_str(include_str!("../../../tests/fixtures/history-v1.json")).unwrap(),
        );
        stored.set_version(1);
        let history = stored.decode().unwrap();
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("Next response."),
            MockStreamEvent::final_response_with_total_tokens(0),
        ]]);
        let request_log = model.clone();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        let outcome = run_with_model(
            model,
            SandboxTurn::for_test(temp.path()),
            None,
            history.clone(),
            None,
            "Next prompt",
            EventSink::new(progress),
        )
        .await
        .unwrap();
        let requests = request_log.requests();
        assert_eq!(
            &requests[0].chat_history[1..1 + history.len()],
            history.as_slice()
        );
        assert_eq!(
            requests[0].chat_history.last(),
            Some(&Message::user("Next prompt"))
        );
        let new_messages = outcome.messages.decode().unwrap();
        assert_eq!(new_messages.len(), 2);
        assert_eq!(new_messages[0], Message::user("Next prompt"));
        assert_eq!(outcome.output, "Next response.");
    }

    #[tokio::test]
    async fn omits_reasoning_params_when_effort_is_not_set() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("Done."),
            MockStreamEvent::final_response_with_total_tokens(0),
        ]]);
        let request_log = model.clone();
        let (progress, _events) = tokio::sync::mpsc::unbounded_channel();
        run_with_model(
            model,
            SandboxTurn::for_test_with_allow_writes(temp.path(), true),
            None,
            Vec::new(),
            None,
            "Do it",
            EventSink::new(progress),
        )
        .await
        .unwrap();
        assert_eq!(request_log.requests()[0].additional_params, None);
        assert_eq!(
            request_log.requests()[0].chat_history.first(),
            Some(&Message::system(PREAMBLE))
        );
    }
}
