use std::collections::HashMap;

use rig::{completion::Message, message::keys_lost_in_round_trip};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use lm_core::error::{Error, Result};

pub(crate) const SCHEMA_VERSION: u32 = 3;

fn current_schema() -> u32 {
    SCHEMA_VERSION
}

/// Opaque provider history. The session header selects the codec; the version
/// is retained per message so concatenating histories never guesses a format.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct StoredHistory(Vec<StoredMessage>);

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(transparent)]
struct StoredMessage {
    value: Value,
    #[serde(skip, default = "current_schema")]
    version: u32,
}

impl StoredHistory {
    pub fn from_values(values: Vec<Value>) -> Self {
        Self(
            values
                .into_iter()
                .map(|value| StoredMessage {
                    value,
                    version: SCHEMA_VERSION,
                })
                .collect(),
        )
    }

    pub fn set_version(&mut self, version: u32) {
        for message in &mut self.0 {
            message.version = version;
        }
    }

    pub fn extend(&mut self, other: &Self) {
        self.0.extend(other.0.iter().cloned());
    }

    pub fn decode(&self) -> Result<Vec<Message>> {
        HistoryDecoder::default().decode(self)
    }

    pub fn encode(messages: Vec<Message>) -> Result<Self> {
        messages
            .into_iter()
            .map(serde_json::to_value)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map(Self::from_values)
            .map_err(|error| Error::Agent(format!("encode session history: {error}")))
    }

    #[doc(hidden)]
    pub fn values(&self) -> Vec<Value> {
        self.0.iter().map(|message| message.value.clone()).collect()
    }
}

/// Carries tool identity across messages and turns during a v1 upgrade.
#[derive(Default)]
pub(crate) struct HistoryDecoder {
    calls: HashMap<String, LegacyCall>,
}

#[derive(Clone, Debug, PartialEq)]
struct LegacyCall {
    id: String,
    provider: Value,
    name: String,
}

impl HistoryDecoder {
    pub(crate) fn decode(&mut self, history: &StoredHistory) -> Result<Vec<Message>> {
        history
            .0
            .iter()
            .enumerate()
            .map(|(index, stored)| {
                let result = (|| {
                    let mut value = stored.value.clone();
                    match stored.version {
                        1 => self.upgrade_message(&mut value)?,
                        2 | SCHEMA_VERSION => {}
                        version => return Err(format!("unsupported history schema {version}")),
                    }
                    let message: Message =
                        serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
                    let round_trip = serde_json::to_value(&message).map_err(|e| e.to_string())?;
                    // Rig intentionally ignores unknown keys. Never silently lose saved
                    // provider data while migrating or resuming a conversation.
                    if !keys_lost_in_round_trip(&value, &round_trip).is_empty() {
                        return Err(
                            "history contains fields the current codec cannot preserve".into()
                        );
                    }
                    Ok(message)
                })();
                result.map_err(|error: String| {
                    Error::Agent(format!(
                        "decode session history message {}: {error}",
                        index + 1
                    ))
                })
            })
            .collect()
    }

    fn upgrade_message(&mut self, value: &mut Value) -> std::result::Result<(), String> {
        let message = object(value)?;
        let role = string(message, "role")?.to_owned();
        if role == "system" {
            return Ok(());
        }
        if role != "user" && role != "assistant" {
            return Err("unknown legacy message role".into());
        }
        let content = message
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .ok_or("legacy message content must be an array")?;
        if content.is_empty() {
            return Err("legacy message content is empty".into());
        }
        for value in content {
            let block = object(value)?;
            let kind = if role == "assistant" {
                // v1 assistant content was untagged. Reject ambiguous shapes rather
                // than adopting serde's first-match behavior and dropping data.
                let candidates: Vec<_> = [
                    ("text", "text"),
                    ("function", "toolcall"),
                    ("content", "reasoning"),
                    ("data", "image"),
                ]
                .into_iter()
                .filter(|(key, _)| block.contains_key(*key))
                .collect();
                if candidates.len() != 1 || block.contains_key("type") {
                    return Err("ambiguous legacy assistant content".into());
                }
                let kind = candidates[0].1.to_owned();
                block.insert("type".into(), Value::String(kind.clone()));
                kind
            } else {
                string(block, "type")?.to_owned()
            };
            match kind.as_str() {
                "text" | "image" | "audio" | "video" | "document" => nest_extras(block, &kind),
                "toolcall" if role == "assistant" => self.upgrade_call(block)?,
                "toolresult" if role == "user" => self.upgrade_result(block)?,
                "reasoning" if role == "assistant" => {}
                _ => return Err("unsupported legacy content type".into()),
            }
        }
        Ok(())
    }

    fn upgrade_call(&mut self, block: &mut Map<String, Value>) -> std::result::Result<(), String> {
        if block.contains_key("provider") {
            return Err("unexpected provider field in legacy tool call".into());
        }
        let old_id = string(block, "id")?.to_owned();
        let call_id = optional_string(block, "call_id")?
            .unwrap_or(&old_id)
            .to_owned();
        let name = block
            .get("function")
            .and_then(Value::as_object)
            .ok_or_else(|| "legacy tool function is missing".to_owned())
            .and_then(|function| string(function, "name"))?
            .to_owned();
        let mut provider = json!({"call_id": call_id});
        if old_id != call_id {
            provider["item_id"] = json!(old_id);
        }
        let call = LegacyCall {
            id: call_id.clone(),
            provider: provider.clone(),
            name,
        };
        for key in [&old_id, &call_id] {
            if self
                .calls
                .get(key)
                .is_some_and(|previous| previous != &call)
            {
                return Err("conflicting legacy tool identifiers".into());
            }
            self.calls.insert(key.clone(), call.clone());
        }
        block.remove("call_id");
        block.insert("id".into(), json!(call_id));
        block.insert("provider".into(), provider);
        Ok(())
    }

    fn upgrade_result(
        &mut self,
        block: &mut Map<String, Value>,
    ) -> std::result::Result<(), String> {
        if ["call", "provider", "name"]
            .iter()
            .any(|key| block.contains_key(*key))
        {
            return Err("unexpected identity fields in legacy tool result".into());
        }
        let old_id = string(block, "id")?;
        let call_id = optional_string(block, "call_id")?;
        let call = self
            .calls
            .get(old_id)
            .or_else(|| call_id.and_then(|id| self.calls.get(id)))
            .ok_or("legacy tool result has no matching call")?;
        if call_id.is_some_and(|id| id != call.id) || !self.calls.contains_key(old_id) {
            return Err("legacy tool result identifiers disagree with its call".into());
        }
        let call = call.clone();
        block.remove("id");
        block.remove("call_id");
        block.insert("call".into(), json!(call.id));
        block.insert("provider".into(), call.provider);
        block.insert("name".into(), json!(call.name));
        let content = block
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .ok_or("legacy tool result content must be an array")?;
        if content.is_empty() {
            return Err("legacy tool result content is empty".into());
        }
        for value in content {
            let block = object(value)?;
            let kind = string(block, "type")?.to_owned();
            if kind != "text" && kind != "image" {
                return Err("unsupported legacy tool result content".into());
            }
            nest_extras(block, &kind);
        }
        Ok(())
    }
}

fn object(value: &mut Value) -> std::result::Result<&mut Map<String, Value>, String> {
    value
        .as_object_mut()
        .ok_or_else(|| "history content must be an object".into())
}

fn string<'a>(object: &'a Map<String, Value>, key: &str) -> std::result::Result<&'a str, String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("missing or empty history {key}"))
}

fn optional_string<'a>(
    object: &'a Map<String, Value>,
    key: &str,
) -> std::result::Result<Option<&'a str>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.is_empty() => Ok(Some(value)),
        _ => Err(format!("invalid history {key}")),
    }
}

/// v1 flattened extras into media/text objects. Preserve every extra key, even
/// one literally named `additional_params`, inside the new named carrier.
fn nest_extras(block: &mut Map<String, Value>, kind: &str) {
    let fields: &[&str] = match kind {
        "text" => &["type", "text"],
        "image" => &["type", "data", "media_type", "detail"],
        _ => &["type", "data", "media_type"],
    };
    let keys: Vec<_> = block
        .keys()
        .filter(|key| !fields.contains(&key.as_str()))
        .cloned()
        .collect();
    let extras: Map<_, _> = keys
        .into_iter()
        .map(|key| {
            let value = block.remove(&key).expect("key collected from this object");
            (key, value)
        })
        .collect();
    if !extras.is_empty() {
        block.insert("additional_params".into(), Value::Object(extras));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig::message::{AssistantContent, UserContent};

    fn legacy(values: Vec<Value>) -> StoredHistory {
        let mut history = StoredHistory::from_values(values);
        history.set_version(1);
        history
    }

    fn fixture() -> StoredHistory {
        legacy(
            serde_json::from_str(include_str!("../../../tests/fixtures/history-v1.json")).unwrap(),
        )
    }

    #[test]
    fn upgrades_v1_without_losing_metadata_or_tool_identity() {
        let original = fixture();
        let messages = original.decode().unwrap();
        let Message::Assistant { id, content } = &messages[1] else {
            panic!()
        };
        assert_eq!(id.as_deref(), Some("msg_1"));
        let AssistantContent::Reasoning(encrypted) = &content[0] else {
            panic!()
        };
        assert_eq!(encrypted.id.as_deref(), Some("rs_1"));
        assert_eq!(encrypted.encrypted_content(), Some("encrypted-reasoning"));
        let AssistantContent::Reasoning(signed) = &content[1] else {
            panic!()
        };
        assert_eq!(signed.first_signature(), Some("reasoning-signature"));
        let AssistantContent::ToolCall(call) = &content[3] else {
            panic!()
        };
        assert_eq!(call.id.as_str(), "call_1");
        assert_eq!(
            call.provider.as_ref().unwrap().item_id.as_deref(),
            Some("fc_item1")
        );
        assert_eq!(call.signature.as_deref(), Some("tool-signature"));
        assert_eq!(
            call.additional_params,
            Some(json!({"provider_extra":"keep"}))
        );
        let Message::User { content } = &messages[2] else {
            panic!()
        };
        let UserContent::ToolResult(result) = &content[0] else {
            panic!()
        };
        assert_eq!(result.call, call.id);
        assert_eq!(result.provider, call.provider);
        assert_eq!(result.name, "read");
        let encoded = StoredHistory::encode(messages.clone()).unwrap();
        assert_eq!(
            encoded.values()[1]["content"][2]["additional_params"],
            json!({
                "phase":"commentary", "openai_responses":{"annotations":[]}
            })
        );
        assert_eq!(encoded.decode().unwrap(), messages);
        // The on-disk shape remains an array; codec versions live in the header.
        assert_eq!(
            serde_json::to_value(&encoded).unwrap(),
            json!(encoded.values())
        );
        assert!(original.values()[1]["content"][2].get("type").is_none());
    }

    #[test]
    fn upgraded_history_builds_a_responses_request() {
        use rig::completion::CompletionRequest;
        let history = fixture().decode().unwrap();
        let request = CompletionRequest {
            model: None,
            preamble: None,
            chat_history: history,
            documents: vec![],
            tools: vec![],
            temperature: None,
            max_tokens: None,
            tool_choice: None,
            additional_params: None,
            output_schema: None,
            record_telemetry_content: false,
        };
        let wire = rig::providers::openai::responses_api::CompletionRequest::try_from((
            "test-model".to_owned(),
            request,
        ))
        .unwrap();
        let value = serde_json::to_value(wire).unwrap();
        let input = value["input"].as_array().unwrap();
        let call = input
            .iter()
            .find(|item| item["type"] == "function_call")
            .unwrap();
        assert_eq!(call["call_id"], "call_1");
        assert_eq!(call["id"], "fc_item1");
        assert_eq!(call["name"], "read");
        let result = input
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .unwrap();
        assert_eq!(result["call_id"], call["call_id"]);
        assert_eq!(result["output"], "hello");
        let reasoning = input.iter().find(|item| item["id"] == "rs_1").unwrap();
        assert_eq!(reasoning["encrypted_content"], "encrypted-reasoning");
    }

    #[test]
    fn legacy_decoder_carries_calls_across_turns_and_concatenation() {
        let values = fixture().values();
        let first = legacy(values[..2].to_vec());
        let second = legacy(values[2..].to_vec());
        let mut decoder = HistoryDecoder::default();
        let mut decoded = decoder.decode(&first).unwrap();
        decoded.extend(decoder.decode(&second).unwrap());
        let mut combined = StoredHistory::default();
        combined.extend(&first);
        combined.extend(&second);
        combined.extend(&StoredHistory::encode(vec![Message::user("next")]).unwrap());
        decoded.push(Message::user("next"));
        assert_eq!(combined.decode().unwrap(), decoded);
    }

    #[test]
    fn legacy_media_and_nested_tool_result_extras_survive() {
        let mut values = fixture().values();
        values[0]["content"].as_array_mut().unwrap().push(json!({
            "type":"image", "data":{"type":"url","value":"https://example.com/image.png"},
            "media_type":"png", "detail":"high", "vendor":42
        }));
        values[2]["content"][0]["content"][0]["vendor"] = json!({"opaque":true});
        let migrated = StoredHistory::encode(legacy(values).decode().unwrap())
            .unwrap()
            .values();
        assert_eq!(
            migrated[0]["content"][1]["additional_params"],
            json!({"vendor":42})
        );
        assert_eq!(
            migrated[2]["content"][0]["content"][0]["additional_params"],
            json!({"vendor":{"opaque":true}})
        );
    }

    #[test]
    fn rejects_ambiguous_or_unmatched_legacy_content_and_unknown_v2_fields() {
        for block in [
            json!({"text":"text", "function":{"name":"read","arguments":{}}}),
            json!({"unexpected":"shape"}),
            json!({"type":"text","text":"already tagged"}),
        ] {
            assert!(
                legacy(vec![json!({"role":"assistant","content":[block]})])
                    .decode()
                    .is_err()
            );
        }
        let values = fixture().values();
        assert!(legacy(vec![values[2].clone()]).decode().is_err());
        let mut mismatched = values.clone();
        mismatched[2]["content"][0]["call_id"] = json!("different-call");
        assert!(legacy(mismatched).decode().is_err());
        let mut unsupported = values;
        unsupported[1]["content"][0]["unknown_reasoning_metadata"] = json!(true);
        assert!(legacy(unsupported).decode().is_err());
        assert!(
            StoredHistory::from_values(vec![json!({
                "role":"assistant","content":[{"type":"text","text":"hello","unrecognized":true}]
            })])
            .decode()
            .is_err()
        );
    }

    #[test]
    fn v2_messages_use_the_current_rig_codec() {
        let expected = vec![Message::user("saved before attachment support")];
        let mut history = StoredHistory::encode(expected.clone()).unwrap();
        history.set_version(2);
        assert_eq!(history.decode().unwrap(), expected);
    }

    #[test]
    fn single_identifier_calls_and_empty_text_roundtrip() {
        let values = vec![
            json!({"role":"assistant", "content":[{"text":""}, {"id":"call_2", "call_id":null,
                "function":{"name":"bash", "arguments":{"command":"true"}}}]}),
            json!({"role":"user", "content":[{"type":"toolresult","id":"call_2","content":[{"type":"text","text":""}]}]}),
        ];
        let values = StoredHistory::encode(legacy(values).decode().unwrap())
            .unwrap()
            .values();
        assert_eq!(values[0]["content"][0]["text"], "");
        assert_eq!(
            values[0]["content"][1]["provider"],
            json!({"call_id":"call_2"})
        );
        assert_eq!(values[1]["content"][0]["name"], "bash");
    }
}
