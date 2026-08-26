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
    config::Provider,
    error::{Error, Result},
    event::ProgressEvent,
    progress::Progress,
    tools,
};

const MAX_TURNS: usize = 32;
const PREAMBLE: &str = r#"You are a coding agent. Work autonomously until the user's request is resolved or you are blocked. Inspect relevant files before making changes, follow repository-local instructions and conventions, and make precise edits. Do not overwrite or revert unrelated user changes. Verify your work when practical. Keep your final answer concise and state what you completed or what prevented completion."#;

#[derive(Debug)]
pub struct AgentOutcome {
    pub output: String,
    pub messages: Vec<serde_json::Value>,
}

pub async fn run(
    provider: Provider,
    model_name: &str,
    cwd: &Path,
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

    let future = async {
        match provider {
            Provider::Openai => {
                let client = openai::Client::from_env()
                    .map_err(|error| Error::Agent(format!("configure OpenAI: {error}")))?;
                let model = client.completion_model(model_name);
                run_with_model(model, cwd, history, prompt, progress).await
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
                run_with_model(model, cwd, history, prompt, progress).await
            }
        }
    };

    tokio::select! {
        result = future => result,
        signal = tokio::signal::ctrl_c() => {
            match signal {
                Ok(()) => Err(Error::Interrupted),
                Err(error) => Err(Error::Message(format!("listen for interrupt: {error}"))),
            }
        }
    }
}

async fn run_with_model<M>(
    model: M,
    cwd: &Path,
    history: Vec<Message>,
    prompt: &str,
    progress: UnboundedSender<ProgressEvent>,
) -> Result<AgentOutcome>
where
    M: CompletionModel + 'static,
{
    let agent = AgentBuilder::new(model)
        .name("lm")
        .preamble(PREAMBLE)
        .tools(tools::default_tools(cwd.to_path_buf()))
        .default_max_turns(MAX_TURNS)
        .add_hook(Progress::new(progress, cwd.to_path_buf()))
        .build();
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
                return Err(Error::Agent(
                    "stream ended without a final response".into(),
                ));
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

        let (progress, mut events) = tokio::sync::mpsc::unbounded_channel();
        let outcome = run_with_model(
            model,
            temp.path(),
            Vec::new(),
            "Read the note",
            progress,
        )
        .await
        .unwrap();
        assert_eq!(outcome.output, "I read the note.");
        assert!(!outcome.messages.is_empty());
        assert!(
            std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event, ProgressEvent::ToolResult { .. }))
        );
    }
}
