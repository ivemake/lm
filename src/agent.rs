use std::path::Path;

use futures::StreamExt;
use rig::{
    agent::{AgentBuilder, MultiTurnStreamItem},
    client::{CompletionClient, ProviderClient},
    completion::{CompletionModel, Message},
    providers::{chatgpt, openai},
};

use tokio::sync::mpsc::UnboundedSender;

use crate::{
    cli::ReasoningEffort,
    config::{EffectiveSandboxConfig, Provider},
    error::{Error, Result},
    event::ProgressEvent,
    progress::Progress,
    sandbox::SandboxTurn,
    tools,
};

const MAX_TURNS: usize = 512;
const PREAMBLE: &str = r#"You are a coding agent. Work autonomously until the user's request is resolved or you are blocked. Inspect relevant files before making changes, follow repository-local instructions and conventions, and make precise edits. Do not overwrite or revert unrelated user changes. Verify your work when practical. Keep your final answer concise and state what you completed or what prevented completion."#;

#[derive(Debug)]
pub struct AgentOutcome {
    pub output: String,
    pub messages: Vec<serde_json::Value>,
}

pub async fn run(
    provider: Provider,
    model_name: &str,
    workspace_root: &Path,
    cwd: &Path,
    sandbox_config: &EffectiveSandboxConfig,
    effort: Option<ReasoningEffort>,
    history: Vec<serde_json::Value>,
    prompt: &str,
    progress: UnboundedSender<ProgressEvent>,
) -> Result<AgentOutcome> {
    let history = history
        .into_iter()
        .map(|value| {
            serde_json::from_value::<Message>(value)
                .map_err(|error| Error::Agent(format!("decode session history: {error}")))
        })
        .collect::<Result<Vec<_>>>()?;
    let sandbox = tokio::select! {
        result = SandboxTurn::start(sandbox_config, workspace_root, cwd) => result?,
        signal = tokio::signal::ctrl_c() => {
            return match signal {
                Ok(()) => Err(Error::Interrupted),
                Err(error) => Err(Error::Message(format!("listen for interrupt: {error}"))),
            };
        }
    };

    let future = async {
        match provider {
            Provider::Openai => {
                let client = openai::Client::from_env()
                    .map_err(|error| Error::Agent(format!("configure OpenAI: {error}")))?;
                let model = client.completion_model(model_name);
                run_with_model(
                    model,
                    sandbox.clone(),
                    effort,
                    history,
                    prompt,
                    progress.clone(),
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
                let model = client.completion_model(model_name);
                run_with_model(
                    model,
                    sandbox.clone(),
                    effort,
                    history,
                    prompt,
                    progress.clone(),
                )
                .await
            }
        }
    };

    let result = tokio::select! {
        result = future => result,
        signal = tokio::signal::ctrl_c() => {
            sandbox.cancel_active().await;
            match signal {
                Ok(()) => Err(Error::Interrupted),
                Err(error) => Err(Error::Message(format!("listen for interrupt: {error}"))),
            }
        }
    };
    if let Err(error) = sandbox.shutdown().await {
        let _ = progress.send(ProgressEvent::Warning(format!(
            "failed to clean up sandbox: {error}"
        )));
    }
    result
}

async fn run_with_model<M>(
    model: M,
    sandbox: SandboxTurn,
    effort: Option<ReasoningEffort>,
    history: Vec<Message>,
    prompt: &str,
    progress: UnboundedSender<ProgressEvent>,
) -> Result<AgentOutcome>
where
    M: CompletionModel + 'static,
{
    let mut builder = AgentBuilder::new(model)
        .name("lm")
        .preamble(PREAMBLE)
        .tools(tools::default_tools(sandbox.clone(), progress.clone()))
        .default_max_turns(MAX_TURNS)
        .add_hook(Progress::new(progress, sandbox));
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
            Some(Ok(MultiTurnStreamItem::FinalResponse(response))) => break response,
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(Error::Agent(error.to_string())),
            None => {
                return Err(Error::Agent("stream ended without a final response".into()));
            }
        }
    };

    let messages = response
        .messages
        .unwrap_or_default()
        .into_iter()
        .map(|message| {
            serde_json::to_value(message)
                .map_err(|error| Error::Agent(format!("encode session history: {error}")))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(AgentOutcome {
        output: response.output,
        messages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig::test_utils::{MockCompletionModel, MockStreamEvent};

    #[tokio::test]
    async fn executes_a_tool_and_returns_new_history() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("note.txt"), "hello from the tool").unwrap();
        let model = MockCompletionModel::from_stream_turns([
            vec![
                MockStreamEvent::text("I'll read the note first.\n"),
                MockStreamEvent::tool_call_name_delta("call-1", "item-1", "read"),
                MockStreamEvent::tool_call_arguments_delta(
                    "call-1",
                    "item-1",
                    r#"{"path":"note.txt"}"#,
                ),
                MockStreamEvent::tool_call(
                    "call-1",
                    "read",
                    serde_json::json!({ "path": "note.txt" }),
                ),
                MockStreamEvent::final_response_with_total_tokens(0),
            ],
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
            "Read the note",
            progress,
        )
        .await
        .unwrap();
        assert_eq!(outcome.output, "I read the note.");
        let requests = request_log.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| {
            request.additional_params
                == Some(serde_json::json!({
                    "reasoning": { "effort": "high" }
                }))
        }));
        assert!(!outcome.messages.is_empty());
        assert!(
            std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event, ProgressEvent::ToolResult { .. }))
        );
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
            SandboxTurn::for_test(temp.path()),
            None,
            Vec::new(),
            "Do it",
            progress,
        )
        .await
        .unwrap();

        let requests = request_log.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].additional_params, None);
    }
}
