pub use rig::message::Message;
use serde::Deserialize;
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

/// Decode once at the WAL boundary and reject lossy provider round trips.
pub(crate) fn deserialize_messages<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<Message>, D::Error> {
    Vec::<Value>::deserialize(deserializer)?
        .into_iter()
        .map(|value| decode(value).map_err(serde::de::Error::custom))
        .collect()
}

fn decode(data: Value) -> Result<Message> {
    let message = Message::deserialize(&data)
        .map_err(|error| Error::Agent(format!("decode session message: {error}")))?;
    let round_trip = serde_json::to_value(&message)
        .map_err(|error| Error::Agent(format!("encode session message: {error}")))?;
    if !preserves_values(&data, &round_trip) {
        return Err(Error::Agent(
            "session message contains fields the current codec cannot preserve".into(),
        ));
    }
    Ok(message)
}

/// Rig's pairing::safe_start rule in one reverse pass over a closed region.
/// Each flag says whether a suffix may begin at that message.
pub fn suffix_starts<'a>(
    messages: impl DoubleEndedIterator<Item = &'a Message> + ExactSizeIterator,
) -> impl Iterator<Item = (usize, bool)> {
    let mut safe = true;
    messages.enumerate().rev().map(move |(index, message)| {
        if matches!(message, Message::Assistant(_)) {
            safe = true;
        } else if message.results().next().is_some() {
            safe = false;
        }
        (index, safe)
    })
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
            decode(serde_json::to_value(&message).unwrap()).unwrap(),
            message
        );
    }

    #[test]
    fn rejects_fields_the_current_codec_would_discard() {
        let message = json!({
            "role":"assistant",
            "content":[{"type":"text","text":"hello","unrecognized":true}]
        });
        assert!(
            decode(message)
                .unwrap_err()
                .to_string()
                .contains("cannot preserve")
        );
    }
}
