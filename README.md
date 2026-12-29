<p align="center">
  <img src="https://github.com/user-attachments/assets/b9acc6a4-6b83-4f13-ba25-39bdd212459c" width="210" alt="lm">
</p>

<h3 align="center">
  A minimalist, sandboxed coding agent for the command line.
</h3>

<p align="center">
  Token efficiency · Strong isolation · Autonomous execution · Unix composability
</p>

---

```sh
lm "Review this codebase"
lm -w "Fix the failing tests"
lm "Summarize the changes" > changes.md
```

## Why lm?

### Minimal by design

Inspired by the renowned [Pi coding agent](https://pi.dev/), `lm` provides the model with a minimal system prompt and one tool, `bash`. The model uses it to inspect and modify files and run commands through `/bin/sh -lc` in the sandbox.

Fewer tokens spent on the harness, more available for the task.

### Strong isolation

Commands run inside hardware-isolated microVMs powered by [Microsandbox](https://microsandbox.dev/). Filesystem access is explicit, the workspace is read-only by default, and outbound network traffic is controlled through an allowlist.

Environments are defined using standard OCI images or Containerfiles, making them reproducible, shareable, and independent of your host setup.

### Uninterrupted execution

Set the boundaries upfront and let the agent work from start to finish. No permission dialogs, no [approval fatigue](https://aipatternbook.com/approval-fatigue), no babysitting. The agent can inspect, implement, test, and iterate independently within its sandbox.

### Unix-native

`lm` follows the Unix philosophy. Like `git`, it operates through individual commands while maintaining persistent project state. Output goes to stdout, diagnostics to stderr. Compose prompts in your editor, pipe results into other tools, or run entire tasks from scripts and CI.

## Getting started

### Install

```sh
git clone https://github.com/ivemake/lm.git
cd lm
cargo build --locked --release
install -m 755 target/release/lm ~/.local/bin/lm
```

Requires Rust 1.100.0 or newer, and Linux with KVM or macOS with Apple Silicon.

### Configure

```sh
lm auth login codex
lm config --global set model codex/gpt-5.3-codex
```

Supports multiple model providers, including OpenAI, Anthropic, OpenRouter, and Ollama.

### Run

```sh
cd my-project
lm init
lm --new -w "Implement the feature and verify it with tests"
```

## Usage

```sh
lm "Explain this project"          # Read-only
lm -w "Fix the bug"                # Read-write
lm                                 # Compose in $EDITOR

lm --new "Explore alternatives"    # New session
lm --btw "Explain this decision"    # Without modifying history
lm history                         # Inspect conversation history
lm sessions                        # List saved sessions

lm -a design.pdf "Implement this"   # Attach files
lm -e high "Analyze this problem"   # Reasoning effort
lm -m openai/gpt-5.2 "Review this"  # Model override
lm -t review security              # Prompt template
```

Running `lm` without a prompt opens your editor with a Markdown draft. Options such as model, reasoning effort, and sandbox permissions are editable as YAML frontmatter:

```markdown
---
write: true
effort: high
---

Refactor the authentication module and verify it with tests.
```

The workspace is mounted automatically. Additional bind mounts and port forwarding can be configured per invocation:

```sh
# Share an external dataset (read-only by default)
lm -v ~/datasets:/data "Analyze the dataset"

# Grant write access to a specific directory
lm -v ./reports:/output:rw "Generate a report in /output"

# Expose a guest service on the host
lm -L 8080:3000 "Run the development server"

# Access a host service from the guest
lm -R 5432 "Run the database integration tests"
```

See `lm --help` for all commands and options.

## Environments

Define your sandbox in `.lm/config.toml`:

```toml
[sandbox]
image = "debian:stable-slim"
network_allowlist = []
```

Or provide a custom `.lm/Containerfile`:

```dockerfile
FROM node:22-alpine
RUN apk add --no-cache git
```

Keep the agent's environment alongside your source code and version it like any other project dependency.

## Extensibility

`lm` supports `AGENTS.md` for project instructions, the [Agent Skills](https://agentskills.io/) standard for on-demand capabilities, and fully Pi-compatible prompt templates.

Reuse your existing instructions, skills, and prompts. Everything is built on plain files that can be versioned and shared with your team.

## Project status

`lm` is an independently developed project shaped by its author's daily development workflow. The next major milestone is 1.0, with a focus on stability and a well-defined public interface.

Until then, the CLI, configuration, and persistence formats should be considered unstable. Feedback, issues, and contributions are welcome.

## Acknowledgments

Built in Rust with [Rig](https://github.com/0xPlaygrounds/rig) and [Microsandbox](https://microsandbox.dev/).

Inspired by [Pi](https://pi.dev/) and, in particular, Mario Zechner's article [What I learned building an opinionated and minimal coding agent](https://mariozechner.at/posts/2025-11-30-pi-coding-agent/).

Built with care, a love for simplicity, and an appreciation for well-engineered software.

## License

[MIT](LICENSE)
