use std::{
    future::Future,
    num::NonZeroU32,
    path::{Path, PathBuf},
};

use futures::StreamExt;
use rig::{
    completion::{Effort, GenerationOptions, Message, Reasoning},
    driver::DynModel,
    effect::HandlerKey,
    message::UserContent,
    operation::Completion,
};
use rig_agent::{
    agent::{AgentBuilder, MultiTurnStreamItem},
    handlers::Handlers,
    tool::server::ToolServer,
};

use lm_core::{
    BindMounts, Cancellation, Error, EventSink, InvocationHeading, InvocationSession, PortMapping,
    ProgressEvent, ReasoningEffort, RemotePortMapping, Result,
};
use lm_state::{
    config::{EffectiveSandboxConfig, ModelSelection},
    session::SessionWriter,
    skills::PreparedSkills,
};

use crate::{
    budget::ContextBudget,
    model,
    progress::{ProgressCalls, ProgressHook},
    recording::Recording,
    sandbox::{SandboxStart, SandboxTurn},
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

fn mount_preamble(allow_writes: bool, mounts: &BindMounts) -> String {
    if mounts.entries().is_empty() {
        return preamble(allow_writes);
    }
    let mut text = PREAMBLE.to_owned();
    if !allow_writes {
        text.push_str("\n\nThe mount at `/workspace` is read-only. Only explicitly granted writable mounts may be used for persistent host changes.");
    }
    let guest_modes: Vec<_> = mounts
        .entries()
        .iter()
        .map(|mount| (mount.guest(), mount.mode().as_str()))
        .collect();
    text.push_str("\n\nExtra bind mounts (guest path, mode):\n");
    text.push_str(
        &serde_json::to_string(&guest_modes).expect("mount metadata contains only strings"),
    );
    text.push_str("\nRead-only mounts cannot be changed. Changes through writable binds persist on the host. Unmounted writable guest paths are ephemeral.");
    text
}

fn project_preamble(mut text: String, has_instructions: bool) -> String {
    text.push_str(if has_instructions {
        "\n\nRoot AGENTS.md is included in the project context."
    } else {
        "\n\nNo root AGENTS.md was found."
    });
    text.push_str(" Check for nested AGENTS.md only along paths relevant to the task.");
    text
}

pub struct AgentRequest<'a> {
    pub model: &'a ModelSelection,
    pub max_input_tokens: Option<NonZeroU32>,
    pub workspace_root: &'a Path,
    pub cwd: &'a Path,
    pub sandbox: &'a EffectiveSandboxConfig,
    pub effort: Option<ReasoningEffort>,
    pub allow_writes: bool,
    pub ports: &'a [PortMapping],
    pub remote_ports: &'a [RemotePortMapping],
    pub mounts: &'a BindMounts,
    pub history: Vec<Message>,
    pub project_prompt: Option<&'a str>,
    pub skills: Option<PreparedSkills>,
    pub prompt: &'a str,
    pub attachments: &'a [lm_state::session::PreparedAttachment],
    pub attachment_paths: &'a [PathBuf],
    pub session: Option<InvocationSession>,
    pub writer: Option<SessionWriter>,
    pub events: EventSink,
    pub cancellation: Cancellation,
}

#[derive(Debug)]
pub struct AgentOutcome {
    pub output: String,
    pub messages: Vec<Message>,
}

fn invocation_cache_key(session: Option<&InvocationSession>) -> String {
    session.map_or_else(
        || uuid::Uuid::new_v4().to_string(),
        |session| session.id.clone(),
    )
}

struct InvocationPrompt<'a> {
    cache_key: String,
    budget: ContextBudget,
    history: Vec<Message>,
    project: Option<&'a str>,
    skill_catalog: Option<&'a str>,
    user: &'a str,
    attachments: &'a [lm_state::session::PreparedAttachment],
    recording: Option<Recording>,
}

/// Own one complete agent invocation, including sandbox cancellation and
/// shutdown. Every exit after sandbox creation passes through cleanup.
pub async fn run(mut request: AgentRequest<'_>) -> Result<AgentOutcome> {
    let recording = request
        .writer
        .take()
        .map(|writer| Recording::new(writer, request.history.len()));
    let catalog = request.skills.as_ref().map(skill_context);
    let sandbox = SandboxTurn::start_cancellable(
        SandboxStart {
            config: request.sandbox,
            workspace_root: request.workspace_root,
            cwd: request.cwd,
            allow_writes: request.allow_writes,
            ports: request.ports,
            remote_ports: request.remote_ports,
            skills: request.skills,
            mounts: request.mounts,
        },
        &request.cancellation,
    )
    .await;
    let sandbox = match sandbox {
        Ok(sandbox) => sandbox,
        Err(error) => return settle(recording.as_ref(), Err(error)),
    };

    let cache_key = invocation_cache_key(request.session.as_ref());
    let heading = InvocationHeading {
        workspace_root: request.workspace_root.to_owned(),
        session: request.session,
        model: request.model.to_string(),
        effort: request.effort,
        allow_writes: request.allow_writes,
        ports: request.ports.to_vec(),
        remote_ports: request.remote_ports.to_vec(),
        prompt: request.prompt.to_owned(),
        attachment_paths: request.attachment_paths.to_vec(),
        mounts: request.mounts.entries().to_vec(),
    };
    run_started(
        sandbox,
        heading,
        request.events,
        request.cancellation,
        recording.as_ref(),
        |sandbox, events| {
            let recording = recording.clone();
            async move {
                let model = model::connect(request.model).await?;
                let budget = ContextBudget::new(
                    request.model.as_str(),
                    model.spec(),
                    request.max_input_tokens,
                );
                run_with_model(
                    model,
                    sandbox,
                    request.effort,
                    InvocationPrompt {
                        cache_key,
                        budget,
                        history: request.history,
                        project: request.project_prompt,
                        skill_catalog: catalog.as_deref(),
                        user: request.prompt,
                        attachments: request.attachments,
                        recording,
                    },
                    events,
                )
                .await
            }
        },
    )
    .await
}

async fn run_started<F: Future<Output = Result<AgentOutcome>>>(
    sandbox: SandboxTurn,
    heading: InvocationHeading,
    events: EventSink,
    cancellation: Cancellation,
    recording: Option<&Recording>,
    run: impl FnOnce(SandboxTurn, EventSink) -> F,
) -> Result<AgentOutcome> {
    events.emit(ProgressEvent::InvocationHeading(Box::new(heading)));
    let future = run(sandbox.clone(), events.clone());
    tokio::pin!(future);

    let result = tokio::select! {
        result = &mut future => result,
        _ = cancellation.cancelled() => {
            sandbox.cancel_active().await;
            Err(Error::Interrupted)
        }
    };

    // Commit the terminal record before shutdown can delay us. Never use `?`
    // here: a storage error must go through the same sandbox cleanup path.
    let result = settle(recording, result);
    if let Err(error) = sandbox.shutdown().await {
        events.emit(ProgressEvent::Warning(format!(
            "failed to clean up sandbox: {error}"
        )));
    }
    if let Ok(outcome) = &result {
        events.emit(ProgressEvent::FinalResponse(outcome.output.clone()));
    }
    result
}

fn settle(recording: Option<&Recording>, result: Result<AgentOutcome>) -> Result<AgentOutcome> {
    if let Some(recording) = recording {
        recording.finish(&result)?;
    }
    result
}

fn skill_context(skills: &PreparedSkills) -> String {
    let entries =
        serde_json::to_string(skills.catalog()).expect("skill catalog contains only strings");
    format!(
        "Available skills (name, description, guest path):\n{entries}\nWhen a skill matches the task, read its SKILL.md at the listed path before using it. Resolve bundled resources relative to that file. Skills do not grant additional permissions."
    )
}

async fn run_with_model(
    model: impl Into<DynModel<Completion>>,
    sandbox: SandboxTurn,
    effort: Option<ReasoningEffort>,
    invocation: InvocationPrompt<'_>,
    events: EventSink,
) -> Result<AgentOutcome> {
    let InvocationPrompt {
        cache_key,
        budget,
        history,
        project: project_prompt,
        skill_catalog,
        user: prompt,
        attachments,
        recording,
    } = invocation;
    let handlers = Handlers::default();
    let model_key = HandlerKey::from("model");
    let progress_calls = ProgressCalls::default();
    handlers
        .register(
            model_key.clone(),
            crate::retry::RetryingModel::new(
                model,
                budget,
                events.clone(),
                progress_calls.clone(),
                recording.clone(),
            ),
        )
        .map_err(|error| Error::Agent(format!("register completion model: {error}")))?;
    let tool_server = ToolServer::new().run();
    tool_server.add_tools(tools::default_tools(sandbox.clone(), events.clone()));
    let mut builder = AgentBuilder::over_handlers(handlers, "lm", model_key)
        .name("lm")
        .options(GenerationOptions::new().cache_key(cache_key))
        .preamble(project_preamble(
            mount_preamble(sandbox.allow_writes(), sandbox.mounts()),
            project_prompt.is_some(),
        ))
        .tool_server_handle(tool_server)
        .default_max_turns(MAX_TURNS);
    builder = builder.add_hook(ProgressHook::new(events.clone(), progress_calls));
    if let Some(recording) = &recording {
        // Observe the effective dispatch after any argument-rewriting hooks.
        builder = builder.add_hook(recording.clone());
    }
    if let Some(project_prompt) = project_prompt {
        builder = builder.context(project_prompt);
    }
    if let Some(catalog) = skill_catalog {
        builder = builder.context(catalog);
    }
    if let Some(effort) = effort {
        let reasoning = match effort {
            ReasoningEffort::None => Reasoning::Off,
            ReasoningEffort::Minimal => Reasoning::Effort(Effort::Minimal),
            ReasoningEffort::Low => Reasoning::Effort(Effort::Low),
            ReasoningEffort::Medium => Reasoning::Effort(Effort::Medium),
            ReasoningEffort::High => Reasoning::Effort(Effort::High),
            ReasoningEffort::Xhigh => Reasoning::Effort(Effort::XHigh),
        };
        builder = builder.reasoning(reasoning);
    }
    let agent = builder.build();
    let mut prompt_content = Vec::with_capacity(attachments.len() + 1);
    prompt_content.push(UserContent::text(prompt));
    prompt_content.extend(
        attachments
            .iter()
            .map(|attachment| attachment.user_content()),
    );
    let prompt_message = Message::User {
        content: prompt_content,
    };
    let mut stream = agent
        .prompt(prompt_message)
        .history(history)
        .max_turns(MAX_TURNS)
        .tool_concurrency(1)
        .stream();

    let response = loop {
        match stream.next().await {
            Some(Ok(MultiTurnStreamItem::FinalResponse(response))) => break response,
            Some(Ok(MultiTurnStreamItem::ToolResult { tool_result })) => {
                if let Some(recording) = &recording {
                    recording.observe_commit(tool_result);
                }
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(Error::Agent(error.to_string())),
            None => return Err(Error::Agent("stream ended without a final response".into())),
        }
    };

    let output = response.output();
    let mut messages = response.messages;
    if !attachments.is_empty() {
        let first = messages.first_mut().ok_or_else(|| {
            Error::Agent("completed response did not retain its user prompt".into())
        })?;
        *first = Message::user(prompt);
    }
    Ok(AgentOutcome { output, messages })
}

#[cfg(test)]
mod recording_tests;

#[cfg(test)]
mod tests {
    use super::{
        recording_tests::{heading, start_recording},
        *,
    };
    use rig::test_utils::{MockCompletionModel, MockError, MockStreamEvent};

    #[test]
    fn cache_key_follows_the_session_across_invocations() {
        let mut session = InvocationSession {
            id: uuid::Uuid::new_v4().to_string(),
            created: true,
        };
        let key = invocation_cache_key(Some(&session));
        assert_eq!(key, session.id);
        session.created = false;
        assert_eq!(invocation_cache_key(Some(&session)), key);
        session.id = uuid::Uuid::new_v4().to_string();
        assert_ne!(invocation_cache_key(Some(&session)), key);
        assert_ne!(invocation_cache_key(None), invocation_cache_key(None));
    }

    #[test]
    fn workspace_notice_matches_write_permission() {
        assert!(preamble(false).contains(READONLY_NOTICE));
        assert_eq!(preamble(true), PREAMBLE);
    }

    #[tokio::test]
    async fn heading_is_kept_on_provider_setup_failure_after_startup() {
        let temp = tempfile::tempdir().unwrap();
        let expected = heading(temp.path());
        let (session, writer, history) = start_recording(temp.path(), &expected.prompt).await;
        let recording = Recording::new(writer, history.len());
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let result = run_started(
            SandboxTurn::for_test(temp.path()),
            expected.clone(),
            EventSink::new(sender),
            Cancellation::new(),
            Some(&recording),
            |_, _| async { Err(Error::Agent("provider setup failed".into())) },
        )
        .await;
        assert!(matches!(result, Err(Error::Agent(message)) if message == "provider setup failed"));
        assert!(
            matches!(events.try_recv(), Ok(ProgressEvent::InvocationHeading(actual)) if *actual == expected)
        );
        assert!(events.try_recv().is_err());
        drop(recording);
        let guard = session.lock_shared(&Cancellation::new()).await.unwrap();
        assert_eq!(
            guard.load().unwrap().invocations[0].status(),
            "failed (model or agent)"
        );
        assert!(
            !std::fs::read_to_string(session.log_path)
                .unwrap()
                .contains("provider setup failed")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn executes_a_tool_and_returns_new_history() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("note.txt"), "hello from the tool").unwrap();
        // A generic mock provider error is permanent; exercise retries with a real 503.
        let unavailable = |message| {
            MockStreamEvent::Error(MockError::ProviderResponse(
                rig::ProviderResponseError::new(reqwest::StatusCode::SERVICE_UNAVAILABLE, message),
            ))
        };
        let model = MockCompletionModel::from_stream_turns([
            vec![unavailable("initial request failed")],
            vec![
                MockStreamEvent::text("discard this incomplete response"),
                MockStreamEvent::tool_call(
                    "failed-call",
                    "read",
                    serde_json::json!({"path": "note.txt"}),
                ),
                unavailable("stream disconnected"),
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
            vec![unavailable("mid-run request failed")],
            vec![
                MockStreamEvent::text("I read the note."),
                MockStreamEvent::final_response_with_total_tokens(0),
            ],
        ]);
        let request_log = model.clone();
        let (progress, mut events) = tokio::sync::mpsc::unbounded_channel();
        let expected = heading(temp.path());
        let (session, writer, history) = start_recording(temp.path(), &expected.prompt).await;
        let recording = Recording::new(writer, history.len());
        let outcome = run_started(
            SandboxTurn::for_test(temp.path()),
            expected.clone(),
            EventSink::new(progress),
            Cancellation::new(),
            Some(&recording),
            |sandbox, events| {
                run_with_model(
                    model,
                    sandbox,
                    expected.effort,
                    InvocationPrompt {
                        cache_key: session.id.clone(),
                        budget: ContextBudget::for_test(None),
                        history,
                        project: Some("Follow the repository rules."),
                        skill_catalog: None,
                        user: &expected.prompt,
                        attachments: &[],
                        recording: Some(recording.clone()),
                    },
                    events,
                )
            },
        )
        .await
        .unwrap();
        drop(recording);
        let log = std::fs::read_to_string(session.log_path).unwrap();
        assert!(!log.contains("failed-call") && !log.contains("discard this incomplete response"));
        assert_eq!(outcome.output, "I read the note.");
        assert!(request_log.requests().iter().all(|request| {
            request.options.cache_key.as_deref() == Some(session.id.as_str())
                && request.options.reasoning == Some(Reasoning::Effort(Effort::High))
                && request.additional_params.is_none()
        }));
        let requests = request_log.requests();
        assert_eq!(requests.len(), 5);
        let serialized: Vec<_> = requests
            .iter()
            .map(|request| serde_json::to_value(request).unwrap())
            .collect();
        assert!(!serialized[0].to_string().contains("Available skills"));
        assert_eq!(serialized[0], serialized[1]);
        assert_eq!(serialized[1], serialized[2]);
        assert_eq!(serialized[3], serialized[4]);
        assert!(request_log.requests().iter().all(|request| {
            request.chat_history.first().is_some_and(|message| {
                **message == Message::system(project_preamble(preamble(false), true))
            })
        }));
        assert!(requests.iter().all(|request| {
            request.documents.is_empty()
                && serde_json::to_string(&request.chat_history)
                    .unwrap()
                    .contains("Follow the repository rules.")
        }));
        assert!(!preamble(false).contains("Follow the repository rules."));
        assert!(!outcome.messages.is_empty());
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events.iter().any(|event| matches!(event, ProgressEvent::FinalResponse(text) if text == "I read the note.")));
        assert!(
            matches!(events.first(), Some(ProgressEvent::InvocationHeading(actual)) if **actual == expected)
        );
        assert!(
            !events[1..]
                .iter()
                .any(|event| matches!(event, ProgressEvent::InvocationHeading(_)))
        );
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
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ProgressEvent::ToolExecutionStarted { .. }))
                .count(),
            1
        );
        let execution_id = events.iter().find_map(|event| match event {
            ProgressEvent::ToolExecutionStarted {
                internal_call_id, ..
            } => Some(internal_call_id),
            _ => None,
        });
        let result_id = events.iter().find_map(|event| match event {
            ProgressEvent::ToolResult {
                internal_call_id, ..
            } => Some(internal_call_id),
            _ => None,
        });
        assert_eq!(execution_id, result_id);
        assert!(execution_id.is_some());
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
        let stored_messages = serde_json::to_string(&outcome.messages).unwrap();
        assert!(!stored_messages.contains("failed-call"));
        assert!(!stored_messages.contains("Follow the repository rules."));
    }

    #[tokio::test]
    async fn advertises_metadata_and_reads_skill_instructions_on_demand() {
        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path().join(".agents/skills/demo");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: demo\ndescription: Example workflow\n---\nBODY_MARKER",
        )
        .unwrap();
        let paths = lm_state::config::ConfigPaths {
            global: workspace.path().join("config/config.toml"),
        };
        let skills = lm_state::skills::prepare(&paths, workspace.path(), &Cancellation::new())
            .await
            .unwrap()
            .unwrap();
        let catalog = skill_context(&skills);
        // The host fixture has no guest mounts. Read relative to the snapshot;
        // the ignored microVM test covers the real absolute mount path.
        let model = MockCompletionModel::from_stream_turns([
            vec![
                MockStreamEvent::tool_call(
                    "read-skill",
                    "read",
                    serde_json::json!({"path":"demo/SKILL.md"}),
                ),
                MockStreamEvent::final_response_with_total_tokens(0),
            ],
            vec![
                MockStreamEvent::text("Done."),
                MockStreamEvent::final_response_with_total_tokens(0),
            ],
        ]);
        let log = model.clone();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        let outcome = run_with_model(
            model,
            SandboxTurn::for_test(skills.directory()),
            None,
            InvocationPrompt {
                cache_key: invocation_cache_key(None),
                budget: ContextBudget::for_test(None),
                history: vec![],
                project: Some("PROJECT_MARKER"),
                skill_catalog: Some(&catalog),
                user: "Try demo",
                attachments: &[],
                recording: None,
            },
            EventSink::new(progress),
        )
        .await
        .unwrap();
        let history = |i: usize| serde_json::to_string(&log.requests()[i].chat_history).unwrap();
        let first = history(0);
        assert!(
            first.contains("Example workflow")
                && first.contains("/skills/demo/SKILL.md")
                && first.contains("Root AGENTS.md is included")
                && first.contains("PROJECT_MARKER")
        );
        assert!(!first.contains("BODY_MARKER"));
        assert!(history(1).contains("BODY_MARKER"));
        let saved = serde_json::to_string(&outcome.messages).unwrap();
        assert!(saved.contains("BODY_MARKER")); // a normal read tool result
        assert!(!saved.contains("/skills/demo/SKILL.md") && !saved.contains("PROJECT_MARKER"));
    }

    #[tokio::test]
    async fn oversized_initial_request_never_reaches_provider() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("unexpected response"),
            MockStreamEvent::final_response_with_total_tokens(0),
        ]]);
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let project = "project-instructions".repeat(2_000);
        let error = run_with_model(
            model.clone(),
            SandboxTurn::for_test(temp.path()),
            None,
            InvocationPrompt {
                cache_key: invocation_cache_key(None),
                budget: ContextBudget::for_test(NonZeroU32::new(4_000)),
                history: Vec::new(),
                project: Some(&project),
                skill_catalog: None,
                user: "hello",
                attachments: &[],
                recording: None,
            },
            EventSink::new(sender),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("context budget exceeded for mock/test"),
            "{error}"
        );
        assert!(error.contains("configured input limit 4000"), "{error}");
        assert!(!error.contains("project-instructions"));
        assert_eq!(model.request_count(), 0);
        assert!(
            !std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event, ProgressEvent::LlmRequestRetry { .. }))
        );
    }

    #[tokio::test]
    async fn provider_overflow_is_actionable_without_printing_its_body() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let response = rig::ProviderResponseError::new(
            reqwest::StatusCode::BAD_REQUEST,
            "maximum context length exceeded: private provider echo",
        );
        let model = MockCompletionModel::from_stream_turns([vec![MockStreamEvent::Error(
            MockError::ProviderResponse(response),
        )]]);
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let error = run_with_model(
            model.clone(),
            SandboxTurn::for_test(temp.path()),
            None,
            InvocationPrompt {
                cache_key: invocation_cache_key(None),
                budget: ContextBudget::for_test(None),
                history: Vec::new(),
                project: None,
                skill_catalog: None,
                user: "hello",
                attachments: &[],
                recording: None,
            },
            EventSink::new(sender),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains(
                "provider for mock/test reported that the request exceeds its context limit"
            ),
            "{error}"
        );
        assert!(error.contains("set a lower max_input_tokens"), "{error}");
        assert!(!error.contains("private provider echo"));
        assert_eq!(model.request_count(), 1);
        assert!(
            !std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event, ProgressEvent::LlmRequestRetry { .. }))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_model_errors_are_not_retried() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("discarded partial response"),
            MockStreamEvent::tool_call(
                "discarded-call",
                "read",
                serde_json::json!({ "path": "note.txt" }),
            ),
            MockStreamEvent::Error(MockError::Request("unsupported reasoning effort".into())),
        ]]);
        let request_log = model.clone();
        let (progress, mut events) = tokio::sync::mpsc::unbounded_channel();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_with_model(
                model,
                SandboxTurn::for_test(temp.path()),
                Some(ReasoningEffort::Xhigh),
                InvocationPrompt {
                    cache_key: invocation_cache_key(None),
                    budget: ContextBudget::for_test(None),
                    history: Vec::new(),
                    project: None,
                    skill_catalog: None,
                    user: "Do it",
                    attachments: &[],
                    recording: None,
                },
                EventSink::new(progress),
            ),
        )
        .await
        .expect("a permanent error should not enter backoff")
        .unwrap_err();

        assert!(result.to_string().contains("unsupported reasoning effort"));
        assert_eq!(request_log.requests().len(), 1);
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events.iter().any(
            |event| matches!(event, ProgressEvent::TextDelta(text) if text.contains("discarded"))
        ));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProgressEvent::LlmRequestRetry { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProgressEvent::ToolExecutionStarted { .. }))
        );
    }

    #[tokio::test]
    async fn read_returns_images_as_native_tool_content() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use rig::message::{DocumentSourceKind, ToolResultContent};

        const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(
            temp.path().join("pixel.PNG"),
            STANDARD.decode(PIXEL).unwrap(),
        )
        .unwrap();
        let model = MockCompletionModel::from_stream_turns([
            vec![
                MockStreamEvent::tool_call(
                    "call-1",
                    "read",
                    serde_json::json!({"path": "pixel.PNG"}),
                ),
                MockStreamEvent::final_response_with_total_tokens(0),
            ],
            vec![
                MockStreamEvent::text("Done."),
                MockStreamEvent::final_response_with_total_tokens(0),
            ],
        ]);
        let request_log = model.clone();
        let (progress, mut events) = tokio::sync::mpsc::unbounded_channel();
        let outcome = run_with_model(
            model,
            SandboxTurn::for_test(temp.path()),
            None,
            InvocationPrompt {
                cache_key: invocation_cache_key(None),
                budget: ContextBudget::for_test(None),
                history: Vec::new(),
                project: None,
                skill_catalog: None,
                user: "Inspect it",
                attachments: &[],
                recording: None,
            },
            EventSink::new(progress),
        )
        .await
        .unwrap();

        assert!(outcome.messages.iter().flat_map(Message::images).any(
            |image| matches!(&image.data, DocumentSourceKind::Base64(value) if value == PIXEL)
        ));
        let progress = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                ProgressEvent::ToolResult { result, .. } => Some(result),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(progress, ["pixel.PNG — image/png, 67 bytes"]);

        let requests = request_log.requests();
        let Message::User { content } = &**requests[1].chat_history.last().unwrap() else {
            panic!("expected tool-result user message")
        };
        let UserContent::ToolResult(result) = &content[0] else {
            panic!("expected tool result")
        };
        assert!(matches!(
            &result.content[1],
            ToolResultContent::Image(image)
                if matches!(&image.data, DocumentSourceKind::Base64(value) if value == PIXEL)
        ));
    }

    #[tokio::test]
    async fn sends_attachments_as_media_without_persisting_their_bytes() {
        use rig::message::{DocumentSourceKind, UserContent};

        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let path = temp.path().join("pixel.png");
        std::fs::write(&path, b"binary-image-data").unwrap();
        let attachment = lm_state::session::PreparedAttachment::read(&path).unwrap();
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("Done."),
            MockStreamEvent::final_response_with_total_tokens(0),
        ]]);
        let request_log = model.clone();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        let outcome = run_with_model(
            model,
            SandboxTurn::for_test(temp.path()),
            None,
            InvocationPrompt {
                cache_key: invocation_cache_key(None),
                budget: ContextBudget::for_test(None),
                history: Vec::new(),
                project: None,
                skill_catalog: None,
                user: "Describe the image",
                attachments: std::slice::from_ref(&attachment),
                recording: None,
            },
            EventSink::new(progress),
        )
        .await
        .unwrap();

        let request = &request_log.requests()[0];
        let Message::User { content } = &**request.chat_history.last().unwrap() else {
            panic!("expected user message")
        };
        assert!(
            matches!(&content[0], UserContent::Text(text) if text.text == "Describe the image")
        );
        assert!(matches!(
            &content[1],
            UserContent::Image(image)
                if matches!(&image.data, DocumentSourceKind::Base64(value) if value == "YmluYXJ5LWltYWdlLWRhdGE=")
        ));
        let stored = serde_json::to_string(&outcome.messages).unwrap();
        assert!(!stored.contains("YmluYXJ5LWltYWdlLWRhdGE"));
        assert_eq!(outcome.messages[0], Message::user("Describe the image"));
    }

    #[tokio::test]
    async fn bash_tail_is_sent_to_the_provider_and_returned_in_history() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let input = format!("OMITTED_PREFIX\n{}TAIL_END", "row\n".repeat(1_999));
        std::fs::write(temp.path().join("large.txt"), input).unwrap();
        let model = MockCompletionModel::from_stream_turns([
            vec![
                MockStreamEvent::tool_call(
                    "call-1",
                    "bash",
                    serde_json::json!({"command":"cat large.txt"}),
                ),
                MockStreamEvent::final_response_with_total_tokens(0),
            ],
            vec![
                MockStreamEvent::text("Done."),
                MockStreamEvent::final_response_with_total_tokens(0),
            ],
        ]);
        let request_log = model.clone();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        let sandbox = SandboxTurn::for_test(temp.path());
        let outcome = run_with_model(
            model,
            sandbox.clone(),
            None,
            InvocationPrompt {
                cache_key: invocation_cache_key(None),
                budget: ContextBudget::for_test(None),
                history: Vec::new(),
                project: None,
                skill_catalog: None,
                user: "Show the log",
                attachments: &[],
                recording: None,
            },
            EventSink::new(progress),
        )
        .await
        .unwrap();
        sandbox.shutdown().await.unwrap();

        let requests = request_log.requests();
        assert_eq!(requests.len(), 2);
        for history in [
            serde_json::to_string(&requests[1].chat_history).unwrap(),
            serde_json::to_string(&outcome.messages).unwrap(),
        ] {
            assert!(!history.contains("OMITTED_PREFIX"));
            assert!(history.contains("TAIL_END"));
            assert!(history.contains("[Showing lines 2-2001 of 2001. Full output: "));
        }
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
            InvocationPrompt {
                cache_key: invocation_cache_key(None),
                budget: ContextBudget::for_test(None),
                history: Vec::new(),
                project: None,
                skill_catalog: None,
                user: "Do it",
                attachments: &[],
                recording: None,
            },
            EventSink::new(progress),
        )
        .await
        .unwrap();
        assert_eq!(request_log.requests()[0].additional_params, None);
        assert!(
            serde_json::to_string(&request_log.requests()[0].chat_history)
                .unwrap()
                .contains("No root AGENTS.md was found.")
        );
        assert!(request_log.requests()[0].chat_history.first().is_some_and(
            |message| **message == Message::system(project_preamble(preamble(true), false))
        ));
    }
}
