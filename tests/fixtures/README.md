# History compatibility fixture

`history-v1.json` was serialized with `rig-core = 0.40.0`, before the dependency
upgrade. It is an array of messages from a completed turn, not a full session
log. IDs and payloads are synthetic; no credentials or real conversations are
included.

It covers untagged assistant content, flattened text metadata, multiple text
blocks, encrypted and signed reasoning, signed tool calls, dual OpenAI Responses
identifiers, and matching tool results. Tests exercise conversion, provider
request serialization, resumption without duplicate history, and atomic session
migration. Do not regenerate it using the current Rig codec.
