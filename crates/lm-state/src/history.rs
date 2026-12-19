pub use rig::message::Message;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use lm_core::error::{Error, Result};

/// Check that the round trip preserved provider state. Added fields are fine;
/// null object fields may change or disappear, and empty objects may be omitted.
fn preserves_values(original: &Value, round_tripped: &Value) -> bool {
    match (original, round_tripped) {
        (Value::Object(original), Value::Object(round_tripped)) => {
            original.iter().all(|(key, value)| {
                value.is_null()
                    || match round_tripped.get(key) {
                        Some(other) => preserves_values(value, other),
                        None => value.as_object().is_some_and(serde_json::Map::is_empty),
                    }
            })
        }
        (Value::Array(original), Value::Array(round_tripped)) => {
            original.len() <= round_tripped.len()
                && original
                    .iter()
                    .zip(round_tripped)
                    .all(|(value, other)| preserves_values(value, other))
        }
        _ => original == round_tripped,
    }
}

/// One opaque provider message, encoded with the current Rig codec.
#[derive(Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct EncodedMessage(Value);

impl EncodedMessage {
    pub(crate) fn decode(&self) -> Result<Message> {
        let message = Message::deserialize(&self.0)
            .map_err(|error| Error::Agent(format!("decode session message: {error}")))?;
        let round_trip = serde_json::to_value(&message)
            .map_err(|error| Error::Agent(format!("encode session message: {error}")))?;
        if !preserves_values(&self.0, &round_trip) {
            return Err(Error::Agent(
                "session message contains fields the current codec cannot preserve".into(),
            ));
        }
        Ok(message)
    }

    pub(crate) fn encode(message: &Message) -> Result<Self> {
        serde_json::to_value(message)
            .map(Self)
            .map_err(|error| Error::Agent(format!("encode session message: {error}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trip_check_allows_additions_and_omitted_defaults_but_not_data_loss() {
        let original = json!({"nested": [{"value": 1, "null": null, "empty": {}}, null]});
        let with_defaults = json!({"nested": [{"value": 1, "null": false}, null, 2], "added": 3});
        assert!(preserves_values(&original, &with_defaults));
        assert!(preserves_values(&json!({"null": null}), &json!({})));

        for changed in [
            json!({"nested": [{}, null]}),
            json!({"nested": [{"value": 2}, null]}),
            json!({"nested": [{"value": 1}]}),
            json!({"nested": [{"value": 1}, false]}),
        ] {
            assert!(!preserves_values(&original, &changed), "accepted {changed}");
        }
        assert!(!preserves_values(&json!({"empty": []}), &json!({})));
    }

    #[test]
    fn current_message_roundtrips() {
        let message = Message::user("hello");
        assert_eq!(
            EncodedMessage::encode(&message).unwrap().decode().unwrap(),
            message
        );
    }

    #[test]
    fn rejects_fields_the_current_codec_would_discard() {
        let message = EncodedMessage(json!({
            "role":"assistant",
            "content":[{"type":"text","text":"hello","unrecognized":true}]
        }));
        assert!(
            message
                .decode()
                .unwrap_err()
                .to_string()
                .contains("cannot preserve")
        );
    }
}
