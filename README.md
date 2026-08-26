# lm

`lm` is a minimal Unix-native AI agent harness. It has a CLI mode only: every invocation performs one operation and exits.

It is written in Rust and uses [Rig](https://github.com/0xPlaygrounds/rig) for model and tool execution.

## Build

Rust 1.85 or newer is required.

```sh
cargo build --release
install -m 755 target/release/lm ~/.local/bin/lm
```

## Configure

No model is selected by default. Configuration can be user-wide or scoped to the nearest `.lm` context:

```sh
lm config --global set model openai/gpt-5.2

lm init
lm config set model codex/gpt-5.3-codex
```

The only supported key is `model`. Its value must be `<provider>/<model>`, where the provider is `openai` or `codex`; model IDs may contain additional `/` characters. A project model selection overrides the complete global selection.

Global configuration is stored at `$XDG_CONFIG_HOME/lm/config.toml`, falling back to `$HOME/.config/lm/config.toml`. Project configuration is stored in `.lm/config.toml`. Each file stores the selection as one value, for example `model = "openai/gpt-5.2"`. API keys are never written to either file.

### OpenAI API key

The OpenAI provider uses the Responses API through Rig. Set:

```sh
export OPENAI_API_KEY=...
# Optional:
export OPENAI_BASE_URL=...
```

### Codex OAuth

The Codex provider uses a ChatGPT subscription and the Codex Responses backend. Authenticate with the device flow:

```sh
lm auth login codex
lm config --global set model codex/gpt-5.3-codex
```

Credentials use Codex CLI's file format at `$CODEX_HOME/auth.json`, or `~/.codex/auth.json` when `CODEX_HOME` is unset. Existing file-based Codex credentials are reused and refreshed. Keyring-backed Codex credentials are not currently supported.

## Use

```sh
# One-shot request outside a context; nothing is persisted.
lm "What's the capital of France?"

# Initialize a context, then create/resume its current session.
lm init
lm "Implement feature X"

# Switch to a new session.
lm --new "Draft an implementation plan"

# Use current history without appending this turn.
lm --btw "What do you mean by that?"

# Print status; this never contacts a provider.
lm
```

`--btw` suppresses transcript persistence only. Its agent still has `write`, `edit`, and `bash`, so it can modify the working tree.

Nested contexts are allowed. `lm` discovers the nearest `.lm` directory while walking from the invocation directory toward the filesystem root.

## Sessions

A context has this shape:

```text
.lm/
  config.toml
  current -> sessions/550e8400-e29b-41d4-a716-446655440000
  sessions/
    550e8400-e29b-41d4-a716-446655440000/
      log.jsonl
      .lock
```

Session IDs are random UUIDs. Logs contain a versioned header followed by completed turns. A turn stores the user prompt, final response, tool calls, and tool results needed to reconstruct Rig history.

The model selection is resolved from project-over-global configuration on every invocation and parsed internally into separate provider and model values; it is **not pinned to a session**. History is currently replayed without truncation or summarization.

Session updates are locked and atomically replaced. Assistant text is streamed while the model runs, before required persistence completes. A newly selected session remains current if its initial provider call fails, but no failed turn is appended.

## Output contract

For an agent invocation:

- `stdout`: assistant response text, streamed incrementally and newline-terminated.
- `stderr`: tool progress, status messages, warnings, and errors.
- Exit `0`: success.
- Exit `1`: configuration, provider, tool-loop, or persistence failure.
- Exit `2`: invalid CLI syntax.
- Exit `130`: interrupted invocation.

If an agent, persistence, or output error occurs after streaming starts, stdout may contain a partial or complete assistant response.

## Default tools

- `read`: bounded UTF-8 text reads with one-based line offsets.
- `write`: create or completely overwrite a file.
- `edit`: replace text that occurs exactly once.
- `bash`: run `/bin/sh -lc` with bounded output and a timeout.

Relative paths and shell commands run from the directory where `lm` was invoked, not necessarily the context root. These tools are not a sandbox: they have all permissions of the operating-system user running `lm`.

## Limitations

- Unix is required for session symlinks, advisory locks, and shell process groups.
- Session history is unbounded and may eventually exceed a model's context window.
- Rig message serialization is part of the log format, so `rig-core` is pinned while schema version 1 is in use.
- Codex OAuth currently supports file credentials and device login, not Codex keyring storage.
