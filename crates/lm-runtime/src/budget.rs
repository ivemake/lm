//! Best-effort context limits for the prepared requests lm sends to Rig.
use std::num::NonZeroU32;

use rig::{
    catalog::ModelSpec,
    completion::CompletionRequest,
    error::{ErrorKind, ErrorReport},
    json_utils::json_len,
};

const FALLBACK_CONTEXT_WINDOW: u64 = 128_000;
const DEFAULT_OUTPUT_RESERVE: u64 = 16_384;
const REDUCE_INPUT: &str = "Shorten the prompt or remove attachments, use --new in a project to omit session history, or choose a model with a larger context window.";

pub(crate) struct ContextBudget {
    model: String,
    context_window: u64,
    assumed_window: bool,
    model_max_input: Option<u64>,
    model_max_output: Option<u64>,
    configured_max_input: Option<u64>,
}

impl ContextBudget {
    pub(crate) fn new(model: &str, spec: Option<&ModelSpec>, ceiling: Option<NonZeroU32>) -> Self {
        let window = spec.and_then(|spec| spec.context_window).map(u64::from);
        Self {
            model: model.to_owned(),
            context_window: window.unwrap_or(FALLBACK_CONTEXT_WINDOW),
            assumed_window: window.is_none(),
            model_max_input: spec.and_then(|spec| spec.max_input_tokens).map(u64::from),
            model_max_output: spec.and_then(ModelSpec::output_limit).map(u64::from),
            configured_max_input: ceiling.map(|value| u64::from(value.get())),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(ceiling: Option<NonZeroU32>) -> Self {
        Self::new("mock/test", None, ceiling)
    }

    fn limits(&self, max_tokens: Option<u64>) -> (u64, u64, bool) {
        let reserve = max_tokens.unwrap_or_else(|| {
            DEFAULT_OUTPUT_RESERVE
                .min(self.context_window / 4)
                .min(self.model_max_output.unwrap_or(u64::MAX))
        });
        let model_limit = self
            .context_window
            .saturating_sub(reserve)
            .min(self.model_max_input.unwrap_or(u64::MAX));
        let limit = model_limit.min(self.configured_max_input.unwrap_or(u64::MAX));
        (limit, reserve, limit < model_limit)
    }

    /// The effective input limit and its lower, proactive compaction target.
    pub(crate) fn compaction_limits(&self, max_tokens: Option<u64>) -> (u64, u64) {
        let (hard, _, _) = self.limits(max_tokens);
        let soft = hard - (hard / 20).min(2_048);
        (hard, soft)
    }

    pub(crate) fn summary_output_cap(&self, desired: u64) -> Option<u64> {
        // The Codex Responses dialect drops max_output_tokens. Budget for
        // the default reserve on those requests rather than assuming a cap.
        let provider = self.model.split_once('/').map(|(provider, _)| provider);
        (!matches!(provider, Some("codex" | "chatgpt")))
            .then_some(desired.min(self.model_max_output.unwrap_or(u64::MAX)))
    }

    #[cfg(test)]
    pub(crate) fn rejection(&self, request: &CompletionRequest) -> Option<ErrorReport> {
        self.rejection_for_size(request.max_tokens, estimate(request))
    }

    pub(crate) fn rejection_for_size(
        &self,
        max_tokens: Option<u64>,
        estimated: u64,
    ) -> Option<ErrorReport> {
        let (limit, reserve, configured) = self.limits(max_tokens);
        if estimated <= limit && reserve < self.context_window {
            return None;
        }

        let source = if configured { "configured " } else { "" };
        let assumed = if self.assumed_window { "assumed " } else { "" };
        let advice = if configured {
            format!(
                "{REDUCE_INPUT} If the ceiling is too low for this deployment, review max_input_tokens under [models.{:?}] in your global config.toml.",
                self.model
            )
        } else {
            REDUCE_INPUT.to_owned()
        };
        let overage = estimated.saturating_sub(limit);
        Some(ErrorReport::new(
            ErrorKind::Request,
            format!(
                "context budget exceeded for {}: estimated input {estimated} tokens, {source}input limit {limit} ({overage} over budget; {assumed}context window {}, output reserve {reserve}). {advice}",
                self.model, self.context_window,
            ),
        ))
    }

    pub(crate) fn provider_overflow(&self, error: &ErrorReport) -> ErrorReport {
        // Rig classifies HTTP 413 as context overflow; it can also be an HTTP
        // body-size limit (for example, from an attachment or a gateway).
        if is_ambiguous_413(error) {
            return ErrorReport::new(
                ErrorKind::Request,
                format!(
                    "provider for {} rejected the request as too large (HTTP 413). {REDUCE_INPUT}",
                    self.model
                ),
            );
        }
        ErrorReport::new(
            ErrorKind::Request,
            format!(
                "provider for {} reported that the request exceeds its context limit. {REDUCE_INPUT} If this happens repeatedly, set a lower max_input_tokens under [models.{:?}] in your global config.toml.",
                self.model, self.model
            ),
        )
    }
}

pub(crate) fn is_ambiguous_413(error: &ErrorReport) -> bool {
    error.http_status == Some(413) && error.code.as_deref() != Some("context_length_exceeded")
}

pub(crate) fn estimate(request: &CompletionRequest) -> u64 {
    // The Rig baseline already includes the preamble, tools, and native
    // attachments, but excludes the plain-text documents added via .context().
    // Use their rendered form, not the flat estimate for native attachments.
    let documents = request
        .documents
        .iter()
        .map(|doc| (doc.to_string().len() as u64).div_ceil(4));
    // These fields are unused by lm today; Rig represents hosted tools in
    // additional_params rather than in the tool definitions counted above.
    let schemas = request
        .additional_params
        .as_ref()
        .and_then(|params| params.get("tools"))
        .map(json_len)
        .into_iter()
        .chain(request.output_schema.as_ref().map(json_len))
        .map(|bytes| (bytes as u64).div_ceil(4));
    documents
        .chain(schemas)
        .fold(rig_memory::request_estimate(request), u64::saturating_add)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig::{
        catalog::Catalog,
        completion::{Document, Message, ToolDefinition},
        message::{DocumentMediaType, ImageMediaType, ToolName, UserContent},
        providers::registry::ProviderId,
    };
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn fallback_and_configured_ceiling() {
        let budget = ContextBudget::for_test(None);
        assert!(budget.assumed_window);
        assert_eq!(budget.limits(None), (111_616, 16_384, false));
        let budget = ContextBudget::for_test(NonZeroU32::new(100_000));
        assert_eq!(budget.limits(None), (100_000, 16_384, true));
        let budget = ContextBudget::for_test(NonZeroU32::new(200_000));
        assert_eq!(budget.limits(None), (111_616, 16_384, false));
    }

    #[test]
    fn catalog_input_cap_is_not_reduced_twice() {
        let spec = Catalog::builtin()
            .resolve("openai/gpt-5.3-codex")
            .unwrap()
            .spec;
        let budget =
            ContextBudget::new("openai/gpt-5.3-codex", Some(spec), NonZeroU32::new(300_000));
        assert!(!budget.assumed_window);
        assert_eq!(budget.limits(None), (272_000, 16_384, false));
    }

    #[test]
    fn reserves_output_with_partial_metadata_and_small_windows() {
        let spec = ModelSpec::new(ProviderId::catalog("ollama").unwrap(), "test")
            .with_max_input_tokens(110_000)
            .with_max_output_tokens(1_024);
        let budget = ContextBudget::new("ollama/test", Some(&spec), None);
        assert!(budget.assumed_window);
        assert_eq!(budget.limits(None), (110_000, 1_024, false));

        let spec = spec
            .with_context_window(8_192)
            .with_max_output_tokens(8_192);
        let budget = ContextBudget::new("ollama/test", Some(&spec), None);
        assert_eq!(budget.limits(None), (6_144, 2_048, false));
        assert_eq!(budget.limits(Some(5_000)), (3_192, 5_000, false));
        let request = CompletionRequest::new("test").max_tokens(u64::MAX);
        assert!(
            budget
                .rejection(&request)
                .unwrap()
                .message
                .contains("input limit 0")
        );
    }

    #[test]
    fn accepts_exact_budget_and_rejects_one_token_over() {
        let request = CompletionRequest::new("12345678"); // 2 text + 4 message overhead
        assert!(
            ContextBudget::for_test(NonZeroU32::new(6))
                .rejection(&request)
                .is_none()
        );
        let error = ContextBudget::for_test(NonZeroU32::new(5))
            .rejection(&request)
            .unwrap();
        assert!(!error.is_retryable());
        for fragment in [
            "mock/test",
            "estimated input 6",
            "configured input limit 5",
            "1 over budget",
            "assumed context window 128000",
            "[models.\"mock/test\"]",
        ] {
            assert!(error.message.contains(fragment), "{}", error.message);
        }
        assert!(!error.message.contains("12345678"));
    }

    #[test]
    fn counts_messages_tools_documents_and_native_attachments() {
        let request = CompletionRequest::new("hello");
        let base = estimate(&request);
        let request = request.preamble("system instructions");
        assert!(estimate(&request) > base);
        let base = estimate(&request);
        let tool = ToolDefinition::new(
            ToolName::new("bash").unwrap(),
            "Run a command",
            json!({"properties": {"command": {"type": "string"}}}),
        );
        let request = request.tools([Arc::new(tool)]);
        assert!(estimate(&request) > base);
        let base = estimate(&request);
        let doc = Document {
            id: "project instructions".into(),
            text: "é".repeat(4_000),
            additional_props: Default::default(),
        };
        let document_tokens = (doc.to_string().len() as u64).div_ceil(4);
        let request = request.document(doc);
        assert_eq!(estimate(&request), base + document_tokens);
        let base = estimate(&request);
        let mut request = request;
        let Message::User { content } = Arc::make_mut(request.chat_history.last_mut().unwrap())
        else {
            panic!("expected prompt");
        };
        content.push(UserContent::image_base64(
            "aGk=",
            Some(ImageMediaType::PNG),
            None,
        ));
        content.push(UserContent::document_base64(
            "aGk=".repeat(2048),
            Some(DocumentMediaType::PDF),
        ));
        assert_eq!(
            estimate(&request),
            base + 2 * rig_memory::ATTACHMENT_TOKENS as u64
        );
    }
}
