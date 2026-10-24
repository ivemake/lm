use rig::{completion::Message, message::keys_lost_in_round_trip};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use lm_core::error::{Error, Result};

pub(crate) const SCHEMA_VERSION: u32 = 3;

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
