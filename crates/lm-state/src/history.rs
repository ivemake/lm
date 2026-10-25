use rig::completion::Message;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use lm_core::error::{Error, Result};

pub(crate) const SCHEMA_VERSION: u32 = 4;

/// Report non-null values that decoding and re-encoding failed to preserve.
/// Rig intentionally tolerates unknown fields, but persisted history must not
/// silently discard provider state needed for a later request.
fn keys_lost_in_round_trip(original: &Value, round_tripped: &Value) -> Vec<String> {
    fn walk(original: &Value, round_tripped: &Value, path: &mut String, lost: &mut Vec<String>) {
        match (original, round_tripped) {
            (Value::Object(original), Value::Object(round_tripped)) => {
                for (key, value) in original {
                    if value.is_null() {
                        continue;
                    }
                    let checkpoint = path.len();
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(key);
                    match round_tripped.get(key) {
                        Some(round_value) => walk(value, round_value, path, lost),
                        None if value.as_object().is_some_and(serde_json::Map::is_empty) => {}
                        None => lost.push(path.clone()),
                    }
                    path.truncate(checkpoint);
                }
            }
            (Value::Array(original), Value::Array(round_tripped)) => {
                for (index, value) in original.iter().enumerate() {
                    let checkpoint = path.len();
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(&index.to_string());
                    match round_tripped.get(index) {
                        Some(round_value) => walk(value, round_value, path, lost),
                        None => lost.push(path.clone()),
                    }
                    path.truncate(checkpoint);
                }
            }
            (original, round_tripped) if original != round_tripped => lost.push(path.clone()),
            _ => {}
        }
    }

    let mut lost = Vec::new();
    walk(original, round_tripped, &mut String::new(), &mut lost);
    lost
}

/// Opaque provider history encoded with the current Rig message codec.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct StoredHistory(Vec<Value>);

impl StoredHistory {
    pub fn from_values(values: Vec<Value>) -> Self {
        Self(values)
    }

    pub fn extend(&mut self, other: &Self) {
        self.0.extend(other.0.iter().cloned());
    }

    pub fn decode(&self) -> Result<Vec<Message>> {
        self.0
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let message: Message = serde_json::from_value(value.clone()).map_err(|error| {
                    Error::Agent(format!(
                        "decode session history message {}: {error}",
                        index + 1
                    ))
                })?;
                let round_trip = serde_json::to_value(&message).map_err(|error| {
                    Error::Agent(format!(
                        "decode session history message {}: {error}",
                        index + 1
                    ))
                })?;
                // Rig intentionally ignores unknown keys. Never silently lose saved
                // provider data when resuming a conversation.
                if !keys_lost_in_round_trip(value, &round_trip).is_empty() {
                    return Err(Error::Agent(format!(
                        "decode session history message {}: history contains fields the current codec cannot preserve",
                        index + 1
                    )));
                }
                Ok(message)
            })
            .collect()
    }

    pub fn encode(messages: Vec<Message>) -> Result<Self> {
        messages
            .into_iter()
            .map(serde_json::to_value)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map(Self)
            .map_err(|error| Error::Agent(format!("encode session history: {error}")))
    }

    #[doc(hidden)]
    pub fn values(&self) -> Vec<Value> {
        self.0.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn current_messages_roundtrip() {
        let expected = vec![Message::system("instructions"), Message::user("hello")];
        let history = StoredHistory::encode(expected.clone()).unwrap();

        assert_eq!(history.decode().unwrap(), expected);
        assert_eq!(
            serde_json::to_value(&history).unwrap(),
            json!(history.values())
        );
    }

    #[test]
    fn rejects_fields_the_current_codec_would_discard() {
        let history = StoredHistory::from_values(vec![json!({
            "role":"assistant",
            "content":[{"type":"text","text":"hello","unrecognized":true}]
        })]);

        let error = history.decode().unwrap_err().to_string();
        assert!(error.contains("message 1"));
        assert!(error.contains("cannot preserve"));
    }
}
