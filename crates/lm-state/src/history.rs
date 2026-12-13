pub use rig::message::Message;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use lm_core::error::{Error, Result};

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
        if !keys_lost_in_round_trip(&self.0, &round_trip).is_empty() {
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
