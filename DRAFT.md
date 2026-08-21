# Lambda (lm) - a minimalistic unix-native AI agent harness

The agent intentionally has only CLI mode and no interactive shell.
The project is written in Rust with Rig agentic framework.

## Commands

```bash
$ lm config --global set model gpt-5.6-terra

$ lm config set model gpt-5.6-sol

$ lm config get model # project-scope > global
gpt-5.6-sol

$ lm "What's the capital of France?" # Ask an agent without a session. Typically run in a random directory as a one-shot ask
stdout = agent's final result only
stderr = progress/tool execution/status
exit code = outcome

$ lm init
initialized a context in /path/.lm/

$ lm "Implement feature X" # Now we have a context, so executing lm will contribute to the current session (create one if not exists) in the context

$ lm --new "Draft an implementation plan of feature Y" # Start a new session and append a message to it

$ lm --btw "What do you mean by Y?" # Use the current session context, but don't append a new message

$ lm
Session: a84c1e7
Model: gpt-5.6-sol
Started: ...
Last message:
{Last message}
```

Default tools:
- read: read file context
- write: create or completely overwrite files
- edit: patch and modify existing text files
- bash: execute local shell commands

## Context structure

```
.lm/
  config.toml
  current # Symlink to sessions/*/
  sessions/
    a84c1e7/
      log.jsonl
```
