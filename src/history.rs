use rig::completion::Message;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Opaque, schema-v1 representation of provider conversation history.
///
/// The transparent representation deliberately preserves the existing JSON
/// session format while keeping Rig's message codec out of session and
/// application orchestration code.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct StoredHistory(Vec<serde_json::Value>);

impl StoredHistory {
    pub fn from_values(values: Vec<serde_json::Value>) -> Self {
        Self(values)
    }

    pub fn extend(&mut self, other: &Self) {
        self.0.extend(other.0.iter().cloned());
    }

    pub fn decode(&self) -> Result<Vec<Message>> {
        self.0
            .iter()
            .cloned()
            .map(|value| {
                serde_json::from_value(value)
                    .map_err(|error| Error::Agent(format!("decode session history: {error}")))
            })
            .collect()
    }

    pub fn encode(messages: Vec<Message>) -> Result<Self> {
        messages
            .into_iter()
            .map(|message| {
                serde_json::to_value(message)
                    .map_err(|error| Error::Agent(format!("encode session history: {error}")))
            })
            .collect::<Result<Vec<_>>>()
            .map(Self)
    }

    #[cfg(test)]
    pub(crate) fn values(&self) -> &[serde_json::Value] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_as_the_legacy_message_array() {
        let history = StoredHistory::from_values(vec![serde_json::json!({"role": "user"})]);
        assert_eq!(
            serde_json::to_value(history).unwrap(),
            serde_json::json!([{"role": "user"}])
        );
    }
}
