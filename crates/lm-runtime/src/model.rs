use lm_core::{Error, Result};
use lm_state::config::{CODEX_PROVIDER, ModelSelection};
use rig::{
    catalog::Catalog,
    driver::DynModel,
    operation::Completion,
    providers::{
        chatgpt,
        openai::{OpenAIConfig, wire::CallerIdentity},
        registry::{Format, ProviderId},
    },
};

/// Check provider and request format without reading credentials or requiring
/// the model to be listed in Rig's catalog.
pub fn validate_model_reference(selection: &ModelSelection) -> Result<()> {
    let (provider, model) = selection.parts();
    if provider == CODEX_PROVIDER {
        return Ok(());
    }
    let provider_id = ProviderId::catalog(provider)
        .ok_or_else(|| Error::Message(format!("unknown model provider {provider:?}")))?;
    if !provider_id.is_registered() {
        return Err(Error::Message(format!(
            "provider {provider:?} is listed in Rig's catalog but cannot serve completions in this build"
        )));
    }
    // Match Rig's legacy syntax: only a recognized format before the first
    // colon is special. Other colons belong to the model ID (e.g. qwen3:4b).
    if let Some((prefix, id)) = model.split_once(':')
        && let Some(format) = Format::named(prefix)
    {
        if id.is_empty() {
            return Err(Error::Message(format!(
                "invalid model {:?}; model cannot be empty after the request format",
                selection.as_str()
            )));
        }
        if ProviderId::new(provider, format).is_none() {
            return Err(Error::Message(format!(
                "provider {provider:?} does not support request format {prefix:?}"
            )));
        }
    }
    Ok(())
}

pub(crate) async fn connect(selection: &ModelSelection) -> Result<DynModel<Completion>> {
    let (provider, model) = selection.parts();
    if provider == CODEX_PROVIDER {
        let access = crate::oauth::access().await?;
        return Ok(codex_config(access).client().completion(model).erase());
    }
    Catalog::builtin()
        .connect(selection.as_str())
        .map_err(|error| Error::Agent(format!("configure model {:?}: {error}", selection.as_str())))
}

fn codex_config(access: crate::oauth::CodexAccess) -> OpenAIConfig {
    let mut config = OpenAIConfig::with_key(&chatgpt::DIALECT, access.access_token);
    config.account_id = access.account_id;
    config.identity = Some(CallerIdentity {
        originator: "lm".into(),
        user_agent: format!("lm/{}", env!("CARGO_PKG_VERSION")),
    });
    config
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig::{
        completion::{CompletionRequest, GenerationOptions},
        operation::Completion,
        providers::openai::wire::OpenAiWire,
        wire::{Body, Mode, Operation, Wire},
    };
    use std::{net::Ipv4Addr, time::Duration};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        process::Command,
        time::timeout,
    };

    #[test]
    fn reference_check_does_not_require_a_catalog_model_or_credentials() {
        for reference in [
            "openai/private",
            "anthropic/anthropic:private",
            "ollama/qwen3:4b",
            "codex/openai:", // Codex treats the entire suffix as a model ID.
        ] {
            validate_model_reference(&ModelSelection::parse(reference).unwrap()).unwrap();
        }
        for (reference, expected) in [
            ("not-a-provider/test", "unknown model provider"),
            ("voyageai/test", "cannot serve completions in this build"),
            (
                "anthropic/openai:private",
                "does not support request format",
            ),
            (
                "openai/openai:",
                "model cannot be empty after the request format",
            ),
        ] {
            let error =
                validate_model_reference(&ModelSelection::parse(reference).unwrap()).unwrap_err();
            assert!(error.to_string().contains(expected), "{reference}: {error}");
        }
    }

    #[test]
    fn codex_uses_the_subscription_endpoint_and_lm_identity() {
        let config = codex_config(crate::oauth::CodexAccess {
            access_token: "test-token".into(),
            account_id: Some("test-account".into()),
        });
        let wire = OpenAiWire::new(config, "gpt-5.3-codex");
        let key = uuid::Uuid::new_v4().to_string();
        let request =
            CompletionRequest::new("hello").options(GenerationOptions::new().cache_key(&key));
        let request = Completion::prepare(request, &wire.describe()).unwrap();
        let encoded = wire.encode(request, Mode::Streaming).unwrap();
        let Body::Bytes(bytes) = encoded.request.body() else {
            panic!("expected a JSON request body");
        };
        let body: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(body["prompt_cache_key"], key);
        assert_eq!(encoded.request.headers()["session-id"], key);
        assert_eq!(
            encoded.request.uri(),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        let headers = encoded.request.headers();
        assert_eq!(headers["authorization"], "Bearer test-token");
        assert_eq!(headers["chatgpt-account-id"], "test-account");
        assert_eq!(headers["originator"], "lm");
        assert_eq!(
            headers["user-agent"],
            concat!("lm/", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn codex_summary_encodes_as_a_tool_free_sse_request_without_output_cap() {
        use crate::{
            budget::ContextBudget,
            compaction::{History, Targets},
        };
        use rig::{completion::Message, wire::Body};
        use std::{num::NonZeroU32, sync::Arc};

        let config = codex_config(crate::oauth::CodexAccess {
            access_token: "test-token".into(),
            account_id: None,
        });
        let raw = Arc::new(
            CompletionRequest::new("keep this exact request")
                .message(Message::user("older request ".repeat(200))),
        );
        let history = History::new(&raw, 1).unwrap();
        let budget = ContextBudget::new("codex/gpt-5.3-codex", None, NonZeroU32::new(2_000));
        let summary = history
            .prepare(None, &budget, Targets::proactive(1_000, 1_000))
            .unwrap();
        assert_eq!(summary.request.max_tokens, None);
        let encoded = OpenAiWire::new(config, "gpt-5.3-codex")
            .encode(summary.request, Mode::Streaming)
            .unwrap();
        let Body::Bytes(bytes) = encoded.request.body() else {
            panic!("expected JSON body")
        };
        let body: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(body["stream"], true);
        assert!(body.get("max_output_tokens").is_none());
        assert!(
            body.get("tools")
                .is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty))
        );
        let json = body.to_string();
        assert!(json.contains("older request") && !json.contains("keep this exact request"));
    }

    #[test]
    fn codex_metadata_uses_the_subscription_catalog() {
        let client = codex_config(crate::oauth::CodexAccess {
            access_token: "test-token".into(),
            account_id: None,
        })
        .client();
        let model = client.completion(chatgpt::DEFAULT_MODEL).erase();
        let spec = model.spec().expect("listed ChatGPT model");
        assert_eq!(spec.provider.vendor(), "chatgpt");
        assert!(spec.context_window.is_some());
        // The API catalog has an entry, but the subscription catalog doesn't.
        assert!(client.completion("gpt-5.3-codex").erase().spec().is_none());
    }

    #[tokio::test]
    async fn env_connection_fixture() {
        // Use a subprocess so provider environment settings never leak between tests.
        let Ok(reference) = std::env::var("LM_TEST_MODEL_REFERENCE") else {
            return;
        };
        let selection = ModelSelection::parse(&reference).unwrap();
        let model = connect(&selection).await.unwrap();
        assert_eq!(model.id(), Some(selection.parts().1));
        let _ = model
            .call(CompletionRequest::new("hello"))
            .await
            .unwrap_err();

        let missing = ModelSelection::parse("deepseek/unlisted-test-model").unwrap();
        let error = connect(&missing).await.expect_err("missing API key");
        assert!(error.to_string().contains("DEEPSEEK_API_KEY"), "{error}");
    }

    #[tokio::test]
    async fn rig_connects_openai_and_anthropic_using_their_environment() {
        for (reference, base_url_env, key_env, endpoint, (header, expected_credential)) in [
            (
                "openai/unlisted-test-model",
                "OPENAI_BASE_URL",
                "OPENAI_API_KEY",
                "/v1/responses",
                ("authorization", "Bearer test-key"),
            ),
            (
                "anthropic/claude-opus-5-5",
                "ANTHROPIC_BASE_URL",
                "ANTHROPIC_API_KEY",
                "/v1/messages",
                ("x-api-key", "test-key"),
            ),
        ] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "model::tests::env_connection_fixture"])
                .env_clear()
                .env("LM_TEST_MODEL_REFERENCE", reference)
                .env(
                    base_url_env,
                    format!("http://{}/v1", listener.local_addr().unwrap()),
                )
                .env(key_env, "test-key")
                .kill_on_drop(true);
            let request = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut request_line = String::new();
                stream.read_line(&mut request_line).await.unwrap();
                let mut line = String::new();
                let mut credential = None;
                loop {
                    line.clear();
                    assert_ne!(
                        stream.read_line(&mut line).await.unwrap(),
                        0,
                        "incomplete request headers"
                    );
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case(header)
                    {
                        assert!(
                            credential.replace(value.trim().to_owned()).is_none(),
                            "duplicate {header} header"
                        );
                    }
                }
                stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                (request_line, credential)
            };
            let (output, (request_line, credential)) = timeout(Duration::from_secs(10), async {
                tokio::join!(command.output(), request)
            })
            .await
            .unwrap_or_else(|_| panic!("{reference} did not reach the configured local endpoint"));
            let output = output.unwrap();
            assert!(
                output.status.success(),
                "{reference}: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert_eq!(
                request_line.split_whitespace().take(2).collect::<Vec<_>>(),
                ["POST", endpoint]
            );
            assert_eq!(
                credential.as_deref(),
                Some(expected_credential),
                "{reference}: {header}"
            );
        }
    }
}
