use std::path::Path;

use rig::{
    agent::AgentBuilder,
    client::{CompletionClient, ProviderClient},
    completion::{CompletionModel, Message},
    providers::{chatgpt, openai},
};

use crate::{
    config::Provider,
    error::{Error, Result},
    progress::Progress,
    tools,
};

const MAX_TURNS: usize = 32;
const PREAMBLE: &str = r#"You are a coding agent running in a non-interactive Unix CLI.
Work autonomously toward the user's request. Inspect relevant files before changing them, make precise edits, and verify your work when practical.
You have read, write, edit, and bash tools. Tool paths and commands run from the user's invocation directory. These tools are not a security sandbox.
Your final answer should be concise and explain the completed result or clearly state what prevented completion."#;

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
                run_with_model(model, cwd, history, prompt).await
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
                run_with_model(model, cwd, history, prompt).await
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
) -> Result<AgentOutcome>
where
    M: CompletionModel + 'static,
{
    let agent = AgentBuilder::new(model)
        .name("lm")
        .preamble(PREAMBLE)
        .tools(tools::default_tools(cwd.to_path_buf()))
        .default_max_turns(MAX_TURNS)
        .add_hook(Progress)
        .build();
    let response = agent
        .runner(prompt)
        .history(history)
        .max_turns(MAX_TURNS)
        .tool_concurrency(1)
        .run()
        .await
        .map_err(|error| Error::Agent(error.to_string()))?;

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
    use rig::test_utils::{MockCompletionModel, MockTurn};

    #[tokio::test]
    async fn executes_a_tool_and_returns_new_history() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::write(temp.path().join("note.txt"), "hello from the tool").unwrap();
        let model = MockCompletionModel::new([
            MockTurn::tool_call("item-1", "read", serde_json::json!({ "path": "note.txt" }))
                .with_call_id("call-1"),
            MockTurn::text("I read the note."),
        ]);

        let outcome = run_with_model(model, temp.path(), Vec::new(), "Read the note")
            .await
            .unwrap();
        assert_eq!(outcome.output, "I read the note.");
        assert!(!outcome.messages.is_empty());
    }
}
