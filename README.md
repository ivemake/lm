# lm

`lm` is a minimal Unix-native AI agent harness. It has a CLI mode only: every invocation performs one operation and exits.

It is written in Rust and uses [Rig](https://github.com/0xPlaygrounds/rig) for model and tool execution.

### Workspace architecture

The repository is a Cargo workspace split along runtime boundaries rather than
individual features:

- `lm` owns command-line parsing and application orchestration.
- `lm-core` defines cancellation, progress events, errors, and invocation value
  types shared across the process.
- `lm-state` owns configuration, context discovery, session locking, and the
  versioned on-disk history format.
- `lm-runtime` owns providers, retries, OAuth, the agent loop, Microsandbox, and
  the built-in tools used during one prompt.
- `lm-terminal` owns interactive and redirected progress rendering.

Dependencies point inward through these contracts: the state and terminal
crates do not depend on the agent runtime, and the runtime does not depend on
the CLI. The internal crates are not published independently.

## Build

Rust 1.100.0 or newer is required.

```sh
cargo build --locked --release
install -m 755 target/release/lm ~/.local/bin/lm
```

On Debian/Ubuntu, the native build prerequisites include:

```sh
sudo apt-get install build-essential pkg-config libcap-ng-dev
```

Microsandbox is built with local VM, networking, and runtime-download support
only; cloud and OS-keyring support are disabled. Its build script installs the
matching `msb` executable and firmware library under `$MSB_HOME` (by default
`~/.microsandbox`). A first build may download these artifacts. An offline build
needs the matching runtime pair provisioned ahead of time; `--locked` locks Cargo
dependencies, not these external downloads. When deploying to another machine,
provision the matching Microsandbox runtime there too. D-Bus/keyring development
packages are not required by this build.

### Development checks

```sh
cargo fmt --all --check
cargo check --locked --workspace --all-targets
cargo test --locked --workspace --all-targets
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo +1.100.0 test --locked --workspace --all-targets
cargo audit
```

The ordinary tests use mocks/host fixtures and need no provider credentials or
hardware virtualization. Real-microVM tests are ignored by default; run them on
a supported host with access to the OCI registry and a forwarding-capable image:

```sh
LM_FORWARD_TEST_IMAGE=your-forwarding-image:tag \
  cargo test --locked real_microvm_ -- --ignored --test-threads=1
```

Rig's core and agent runtime are pinned together because its serialized message
format is part of session persistence. Microsandbox is pinned because its SDK
and downloaded runtime must be tested together. Review upstream changes before
moving these pins. The current dependency audit reports an unmaintained
`bincode` transitive dependency (RUSTSEC-2025-0141) through Microsandbox; it cannot
be replaced independently without an upstream serialization/runtime change.

## Configure

No model is selected by default. Configuration can be user-wide or scoped to the nearest `.lm` context:

```sh
lm config --global set model openai/gpt-5.2

lm init
lm config set model codex/gpt-5.3-codex
```

The `model` value must be `<provider>/<model>`. Use `codex` for Codex CLI credentials, or a completion provider registered by the bundled version of [Rig](https://github.com/0xPlaygrounds/rig), such as `openai`, `anthropic`, `openrouter`, or `ollama`. Model IDs may contain additional `/` characters. Rig can connect to unlisted model IDs, though some providers need catalog metadata to send requests. For Rig providers, Rig also interprets the legacy `<provider>/<format>:<model>` spelling.

A project model selection overrides the complete global selection. For one prompt, `--model` can override either configured selection without changing configuration. `lm` checks the selected provider and any explicit request format before preparing a turn. These checks do not require credentials or a catalog entry for the model. Credentials and model availability are checked separately when connecting or sending a request.

Global configuration is stored at `$XDG_CONFIG_HOME/lm/config.toml`, falling back to `$HOME/.config/lm/config.toml`, and supports both `model` and sandbox settings. Shareable project sandbox settings are stored in `.lm/config.toml`. Personal project model selection is stored in `.lm/config.local.toml`, which is gitignored and supports only `model`:

```toml
# .lm/config.local.toml
model = "codex/gpt-5.3-codex"
```

`lm config set model …` writes the local file automatically; `lm config set sandbox.… …` writes the shared project file. Global commands still write the global file. Missing or empty local configuration falls back to the global model. The `model` key is not accepted in project `.lm/config.toml`; there is no automatic migration. API keys are never written to these files.

Every agent invocation runs its tools in a [microsandbox](https://microsandbox.dev/) microVM. Sandbox configuration is optional because it has built-in defaults, but sandboxing itself is always enabled:

```toml
# .lm/config.toml
[sandbox]
image = "alpine"
memory_mib = 1024
vcpus = 1
network_allowlist = [
  "api.example.com:443",
  "*.githubusercontent.com:443",
]
```

Sandbox resource and network fields merge independently from built-in defaults to global configuration to project configuration. Project values win. `network_allowlist` is replaced as one field rather than combined, so a project can set `[]` to override a global list and deny all network access.

As an alternative to `sandbox.image`, place a `Containerfile` beside the scope's `config.toml`: `.lm/Containerfile` for a project, or `$XDG_CONFIG_HOME/lm/Containerfile` (falling back to `$HOME/.config/lm/Containerfile`) globally. The project image source is atomic: a project `sandbox.image` or `Containerfile` replaces either kind of global image source. A single scope cannot contain both `sandbox.image` and `Containerfile`.

```dockerfile
FROM alpine:latest
RUN apk add --no-cache git
```

`lm` builds this file on first use with Docker, or Podman when Docker is not installed, and caches it in Microsandbox under a BLAKE3 hash of the file contents. Docker receives the Containerfile on stdin via `docker build ... -`; Podman uses `podman build ... -f - .` from a fresh empty directory. No project or configuration directory is supplied as the build context, so `COPY` and `ADD` cannot read host files. Changing the Containerfile selects a new image; changing only the contents behind a mutable `FROM` tag does not, so pin base images by digest when reproducibility matters.

Supported sandbox keys are `sandbox.image`, `sandbox.memory_mib`, `sandbox.vcpus`, and `sandbox.network_allowlist`. `sandbox.image` must be an OCI image reference; host rootfs paths are rejected. The keys can also be changed through the CLI:

```sh
lm config --global set sandbox.memory_mib 2048
lm config set sandbox.vcpus 2
lm config set sandbox.network_allowlist '["api.example.com:443"]'
```

The allowlist accepts exact DNS names, IP addresses, and leftmost `*.` DNS wildcards, with an optional TCP port. An omitted port permits that destination on any TCP port. `*.example.com` permits subdomains but not the apex `example.com`. An empty list disables the VM's network interface unless `-L` is used; with published ports, outbound access remains denied. DNS and direct-IP traffic are enforced by microsandbox's deny-by-default network policy; private, link-local, host, and metadata destinations remain denied unless their IP is explicitly listed.

### Provider credentials

Rig reads each provider's environment settings. For example, OpenAI uses the Responses API by default and reads:

```sh
export OPENAI_API_KEY=...
# Optional:
export OPENAI_BASE_URL=...
```

For Anthropic, use `ANTHROPIC_API_KEY` and a model such as `anthropic/claude-opus-5-5`. Other Rig providers use their own environment variables; local providers such as Ollama may not need a key. `lm auth login` manages Codex credentials only, not environment credentials for other providers.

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
lm -w "Implement feature X"

# Switch to a new session.
lm --new "Draft an implementation plan"

# Use current history without appending this turn.
lm --btw "What do you mean by that?"

# Attach one or more files as native model inputs.
lm -a design.pdf "Review this design"
lm --attach screenshot.png -a error.gif "Compare these files"

# Select a model for one invocation without changing configuration.
lm --model openai/gpt-5.2 "Use this model"
lm -m codex/gpt-5.3-codex "Use this model instead"

# Set reasoning effort for one invocation.
lm --effort high "Solve this carefully"
lm --write -e low "Make this small edit"

# Review or plan without allowing guest tools to modify the workspace.
lm "Review this code without changing it"
lm "Draft an implementation plan"

# List the templates you can run here, or the skills available to a prompt.
lm templates
lm skills

# Print status and compact history without contacting a provider.
lm history

# Print complete saved user prompts and final assistant responses.
lm history -f
lm history --full
```

### Compose a prompt

```sh
lm                           # Compose in $EDITOR
lm -w -e high                # Compose with write and effort prefilled
lm -i "Implement the plan"   # Edit this text before sending
lm --edit -t review tests    # Edit the expanded template
```

Without a prompt or subcommand, `lm` opens the editor. With a positional prompt
or `-t NAME`, it still runs immediately unless you pass `-i` / `--edit`.
The editor (default `vi`) uses the controlling terminal, so `lm > answer.md`
keeps editor output out of the answer. In automation without a terminal, pass
a prompt explicitly. `$EDITOR` can contain quoted arguments such as
`code --wait`; use an editor that waits until you finish saving.
The draft is stored in a private temporary directory. `TMPDIR` must resolve
to a location outside the workspace. Interrupting `lm`,
terminating it, or hanging up during editing cancels the editor job and removes
the temporary directory without starting a turn. Outside draft preparation,
`SIGHUP` and `SIGTERM` keep their usual behavior. With shell job control,
Ctrl-Z suspends the whole job (including a pipeline); `fg` resumes editing.
The saved draft must be a regular file; editors may replace it when saving.

The draft starts with a YAML settings block. Only explicit options are prefilled;
the comment is always present. For example:

```markdown
---
# Optional settings: template, model, effort, write, to-host, to-guest, mounts.
write: true
effort: high
to-host: ["8080:3000"]
to-guest: [5432]
mounts: ["./fixtures:/fixtures:ro"]
---
Review the changes and run the tests.
```

The saved header replaces the editable CLI options. Removing `write` restores
read-only workspace access; removing `model` uses the configured model. The forwarding
keys name the listener side: `to-host` is `-L` (host listener → guest destination),
and `to-guest` is `-R` (guest listener → host destination). Port pairs use
`listener:destination` order, just like the CLI. `mounts` is a list of quoted
`HOST:GUEST[:ro|rw]` values. Removing it clears all extra mounts. `--new`, `--btw`, and attachments
remain CLI-only. Only the resulting prompt is sent and recorded. If it is blank,
the run is cancelled, even with attachments. An editor failure or invalid draft
also stops before a session or sandbox starts.

`lm --edit -t review tests` expands `review` with the CLI arguments before
opening the editor. It does not set `template:` in the header. Edit the result
freely: without a template setting, the saved body is sent literally.

To edit the *input* to `review` instead, run `lm` and save a draft like this:

```markdown
---
template: review
---
API stability
```

With `template:` set, a blank body supplies no arguments, so template defaults
apply. A nonblank body is one literal argument (`$1`), including spaces, quotes,
and any final newline. Adding or changing `template:` over existing prose uses
that prose as input; you do not need to clear it first. If the template does
not use the supplied argument, `lm` stops rather than silently dropping it.

### Read session history

`lm history` prints session metadata followed by a compact history of all
completed turns, without contacting a provider:

```text
Session: <session UUID>
Model: <configured model>
Started: <timestamp>

1  Draft a plan: implement XYZ
   ↳ Plan: modify parser, dispatcher, tests...

2  Implement the plan
   ↳ Implemented parser support and...
```

Each number identifies a saved user/assistant pair, starting at 1 within each
session. IDs follow the append-only log order, including for existing sessions;
`--new` restarts numbering. Failed or interrupted invocations and `--btw` do not
consume IDs. Tool calls and intermediate assistant messages are not separate
turns in this display.

Prompts and final responses are shown as local excerpts, not generated summaries.
Whitespace is collapsed, terminal controls are sanitized, and each excerpt is
limited to 100 display columns (including `...` when truncated). Empty text is
shown as `(empty)`. Full text remains unchanged in the session log. Empty sessions
show metadata only; normal prompt output is unchanged.

`lm history -f` (or `--full`) retains the same metadata and turn IDs but displays
complete message bodies under `User:` and `Assistant:` headings:

```text
1  User:
Review this function.
Focus on error handling.

   Assistant:
The function has two issues:

1. ...
2. ...
```

Full mode does not truncate messages. On terminal stdout, only assistant bodies
are rendered as terminal Markdown, just like live answers; prompts, labels, and
metadata remain literal text. When stdout is piped or redirected, assistant
bodies retain their Markdown source. In both cases, terminal controls in saved
messages are sanitized, tabs expand to four spaces, and carriage returns
normalize to newlines; this is readable text, not a byte-for-byte export.
Empty bodies are shown as `(empty)`.
Both modes show only saved user prompts and final assistant responses, never tool
calls, tool results, or intermediate assistant prose. They read the current
session in the nearest context, not every saved session, and do not change the
log or current-session pointer. No context or no current session produces
metadata only.

The `-f` / `--full` option belongs only to `history`. To send the single-word
prompt `history` instead of invoking the command, use `lm -- history`.

To display just one complete saved turn, use:

```sh
lm show       # Latest completed turn in the current session
lm show 3     # Turn 3, using the ID from lm history
```

`show` prints the original turn ID with `User:` and `Assistant:` headings,
without session or model metadata. It uses the same full-body formatting and
terminal sanitization as `history --full`: assistant Markdown is rendered only
on terminal stdout, and user prompts stay literal. It excludes tool calls, tool
results, and intermediate assistant prose. IDs are 1-based within the current session;
`--new` restarts numbering. The nearest enclosing context determines the current
session. Reading a turn does not change the log or current-session pointer and
requires no model configuration, credentials, provider calls, or sandbox.

Zero, negative, nonnumeric, overflowing, or extra turn arguments are usage errors
(exit status 2). Missing context, missing current session, empty history, and
nonexistent turn IDs produce an error (exit status 1). Errors go to stderr with
empty stdout. To send the literal prompt `show`, use `lm -- show`.

### List and switch sessions

```sh
lm sessions                 # 20 most recently updated sessions, newest first
lm sessions --limit 50      # At most 50 sessions
lm sessions --all           # Every saved session
lm switch 550e8400-e29b-41d4-a716-446655440000
```

Both commands operate in the nearest enclosing context and need no model
configuration, credentials, provider calls, or sandbox. Output goes directly to
stdout without a pager. Missing context is an error; neither command creates a
session implicitly.

The listing includes the full session UUID, `UPDATED` (for example, `2 minutes
ago`), and a sanitized, truncated excerpt of the first prompt. `*` marks the
current session without pinning it to the top. Sessions without completed turns
show `(no turns)`; an empty store prints `No sessions found.`

Updated time is the last saved turn's completion time, falling back to creation
time for sessions without turns. Sorting uses actual timestamps, not filesystem
modification times or the displayed relative age. Ties use creation time newest
first, then session UUID ascending. Reading or switching sessions and failed or
interrupted turns do not change updated time. Relative ages are rounded down to
the largest whole unit (seconds through years, using 30-day months and 365-day
years); subsecond and future timestamps display `0 seconds ago`.

When bare `lm sessions` truncates the results, it ends with a note such as:

```text
Showing 20 of 137 sessions. Use --limit N or --all to show more.
```

The note is omitted with 20 or fewer sessions and whenever `--limit` or `--all`
is explicit. `--limit` requires a positive integer and cannot be combined with
`--all`.

`switch` requires a full hyphenated session UUID, not a prefix. It validates the
saved session and atomically selects it for subsequent prompts, `history`, and
`show`, printing `Switched to session <UUID>.` It does not alter logs or model
configuration. Selecting the already-current session succeeds without changing
the pointer; an in-flight prompt remains attached to its previously selected
session. Unknown, corrupt, or symlinked session directories are errors and leave
the current pointer unchanged. Listing also reports corrupt sessions rather than
silently omitting them. Usage errors exit with status 2; store errors exit with
status 1, with diagnostics on stderr and empty stdout.

To send either command name as a literal prompt, use `lm -- sessions` or
`lm -- switch`.

`--btw` suppresses transcript persistence only. Workspace access is read-only by default; combine it with `-w` / `--write` to allow working-tree changes without appending the turn.

### Bind mounts

Use `-v` or `--mount` to share an existing host file or directory with the VM:

```sh
lm -v ./input.toml:/inputs/config.toml \
   -v ./fixtures:/fixtures:ro \
   --mount ./out:/output:rw "Write the report to /output"
```

Repeat the option for each `HOST:GUEST[:ro|rw]` mapping. The default is `ro`,
including for directories. Files only support `ro`; directories support both
modes. Relative host paths are resolved from where you ran `lm`. Guest paths
must be absolute. Quote a mapping that contains spaces. Paths must be UTF-8
and cannot contain `:`, `,`, or `;`. `lm` does not create missing host sources
or support Docker named volumes.

`-w` controls only the `/workspace` mount. You can make one workspace
subdirectory writable by binding it elsewhere with `:rw`, without enabling
writes through `/workspace`. Changes made through the writable alias persist
on the host and are visible through both paths. `-w` does not make an extra
`ro` mount writable. Mount grants end when the VM stops and are not saved to
configuration or reused with the session.

Guest targets cannot overlap each other or cover reserved paths such as
`/workspace`, `/skills`, or `/.msb`. Symlinked guest parent directories are
rejected. An existing image entry at a file mount target is covered without
following it. A host source cannot expose the active `.lm` directory or private Microsandbox storage. When
using skills, keep `TMPDIR` outside the shared host directories; when using
`-R`, do not share the host directory containing its private staging under
`/tmp`.

### Port forwarding

`-L` / `--local-forward` publishes a guest TCP service on host loopback.
`-R` / `--remote-forward` exposes a host-loopback TCP service on guest loopback.
**Local means host; remote means guest.**

```sh
lm -L 3000 "Run the development server"
lm -L 8080:3000 "Run the app on guest port 3000"
lm -R 15432:5432 "Access the host database through guest localhost:15432"
lm -L 8080:3000 -R 15432:5432 "Run the app using the host database"
```

The first port is always the listener and the second the destination:
`-L HOST:GUEST`, `-R GUEST:HOST`. A single number uses identical ports.
Both options are repeatable and can be combined. Listener ports must be unique
on each side, including across short and long option forms; the same number on opposite sides is
valid. All ports must be in `1..=65535`. Direction is
never inferred from whether a port is occupied.

Listeners bind only to `127.0.0.1`. For `-L`, guest servers should listen on
`0.0.0.0`, not only guest loopback. For `-R`, the destination is actual host
`127.0.0.1`, so an existing host service can remain bound to loopback.
Forwarding is TCP-only, is not saved in configuration or history, and ends when
the invocation's sandbox stops.

**Reverse forwarding requires `socat` with VSOCK support in the guest image**
(and `/bin/sh` and `grep`). Stock Alpine does not include socat. Build and select
an OCI image containing it, for example:

```dockerfile
FROM alpine:latest
RUN apk add --no-cache socat
```

`lm` does not install guest packages or expand network access automatically.
Missing helpers and guest listener bind failures fail sandbox startup with a
mapping-specific error. Reverse forwards use dedicated vsock routes to private
host relays, each restricted to one host-loopback destination; they work with
an empty outbound allowlist and do not require enabling the VM's IP network.
Each mapping allows up to 256 active relay connections. Publishing with `-L`
permits only loopback ingress to the requested guest ports, without expanding
the outbound allowlist.

Host listening ports are checked for availability before startup. Microsandbox
starts its published-port listeners asynchronously, so another process claiming
a host port after that check can still prevent `-L` forwarding. A destination
service need not be running at startup; connections fail until it is available.

To run the opt-in forwarding integration test on a virtualization-capable host,
set `LM_FORWARD_TEST_IMAGE` to an OCI image containing `socat` and BusyBox:

```sh
LM_FORWARD_TEST_IMAGE=your-forwarding-image:tag \
  cargo test real_microvm_forwards_both_directions -- --ignored
```

`--model` (`-m`) accepts the same provider-qualified `<provider>/<model>` value as the `model` configuration key. It overrides the project and global model selections for that prompt only, and does not update configuration or pin the session to a model. Continuing a session with a different model replays the existing history normally. The option cannot be used with administrative subcommands.

`--effort` (`-e`) accepts `none`, `minimal`, `low`, `medium`, `high`, or `xhigh`. It applies only to that invocation and is sent to every model request in its tool loop. If omitted, the provider's default is preserved. Support for a particular effort level depends on the selected model; unsupported combinations are reported as provider errors.

Nested contexts are allowed. `lm` discovers the nearest `.lm` directory while walking from the invocation directory toward the filesystem root.

For prompt invocations, `lm` also reads an optional UTF-8 `AGENTS.md` from the
workspace root. Inside a context this is the directory containing the nearest
`.lm`; outside a context it is the invocation directory. Only that exact,
case-sensitive root file is loaded—nested files are not discovered or merged.
Its contents are supplied as transient user context, not as part of the system
prompt, the visible user prompt, or saved session history. The file is read
fresh once per invocation, so edits apply to the next prompt. A missing file is
ignored; other read errors fail the invocation before a session or sandbox is
created. Status and administrative commands do not read it.

### Templates

`lm -t NAME [ARG...]` (or `lm --template NAME [ARG...]`) sends a named
Markdown template as the user prompt. For project templates, run `lm init` at
the project root first, including after a fresh checkout. It creates missing
local state without replacing existing files. For example, save this as
`.lm/templates/review.md`:

```markdown
---
description: Review staged changes
argument-hint: "[focus]"
---
Review the staged changes for ${1:-correctness}.
```

```sh
lm -t review                   # Review the staged changes for correctness.
lm -t review stability         # Review the staged changes for stability.
lm --btw -t review "API stability"
```

Use the filename without `.md`, not a path. The nearest context's
`.lm/templates/` takes precedence over `$XDG_CONFIG_HOME/lm/templates/`
(default: `$HOME/.config/lm/templates/`). Outside a context, only the global
location is used. A broken project template is an error, not a reason to use
the global one. The `templates` directory and template file cannot be symlinks.

Run `lm templates` to list the effective names in sorted order without running
an agent, configuring a model, or creating a context or session:

```text
NAME    ARGUMENT HINT       DESCRIPTION
ask     (no argument hint)  (no description)
review  [focus]             Review staged changes
```

`argument-hint` and `description` are optional frontmatter strings. Missing or
blank values use the placeholders above. The listing never expands or prints
template bodies. An empty catalog prints `No templates found.` A broken winning
template fails the command with a diagnostic on stderr and no partial table;
a shadowed global file is not validated. Use `lm -- templates` for the literal
prompt or `lm -t templates` to run a template of that name.

Templates support [Pi substitutions](https://docs.pi.dev/latest/prompt-templates):
`$1`, `$2`, … for individual arguments; `$@` or `$ARGUMENTS` for all arguments
joined with spaces; `${1:-default}` and `${@:-default}` for a fallback when
empty; and `${@:N}` or `${@:N:L}` for a one-based slice of arguments. Quote
multiword arguments in your shell. Use `--` before arguments starting with a
hyphen. Optional YAML frontmatter is omitted. Substitution happens once, with
no shell evaluation. Both the file and expanded text are limited to 4 MiB.
When run directly, a template that expands to blank text requires at least one `--attach` file.
Normal prompt flags and history rules apply; history records the expanded text.
`lm "review stability"` remains a literal prompt.

### Skills

Skills are reusable instructions that `lm` advertises automatically and the
agent reads when relevant. Install a skill by placing its directory in either:

- `<workspace-root>/.agents/skills/` (same root as `AGENTS.md`), or
- `$XDG_CONFIG_HOME/lm/skills/` (default: `$HOME/.config/lm/skills/`).

For example, save this as `.agents/skills/release-notes/SKILL.md` and put your
Markdown template beside it at `templates/notes.md`:

```markdown
---
name: release-notes
description: Draft release notes from the current project's changes.
---
Read `templates/notes.md` relative to this skill directory. Inspect the project
changes and draft notes using the sections in the template.
```

Run `lm "Draft release notes"` as usual. Before each prompt `lm` snapshots the
immediate child directories containing a file named exactly `SKILL.md` (case-sensitive).
If both scopes define the same name, the project **replaces the entire global bundle**. A malformed
winning skill stops the prompt before session or VM startup; missing roots and
unrelated directories are fine.

Run `lm skills` to see the effective catalog without configuring a model, starting
an agent, or changing session state. It uses the same snapshot and validation as
prompt invocations. It prints a table with `NAME` and `DESCRIPTION` columns,
sorted by name, or `No skills found.` if the catalog is empty. An invalid
winning bundle produces an error instead of a partial list. Other administrative
commands do not scan skills. To send the literal prompt `skills`, use `lm -- skills`.

Only name, description, and guest path are added as transient user context,
not the instruction body. The agent can read `/skills/<name>/SKILL.md` and its
bundled references, templates, or scripts on demand. The snapshot is read-only
even under `--write`; edits to source bundles take effect next invocation. The
catalog is not saved, but tool calls and results (including files read) follow
the usual session history rules. Install only skills you trust: scripts are
never run during discovery, but the agent can run them in the guest with the
invocation's existing workspace and network permissions.

`SKILL.md` must be UTF-8 with YAML frontmatter. `name` must match its directory:
1–64 lowercase ASCII letters, digits, or single hyphens (not at either end).
`description` must be nonblank and at most 1,024 characters. Extra frontmatter
fields do not grant permissions. Symlinked skill directories, symlinks inside
bundles, and special files are rejected. Limits per invocation: 128 skills,
4,096 entries inside bundles, 32 nested directories, and 64 MiB total; each
manifest is limited to 256 KiB including at most 16 KiB of YAML. Staging needs
a temporary directory outside the mounted workspace (`TMPDIR` can override it).

### File attachments

`-a PATH` / `--attach PATH` attaches a file to the user message through Rig's
native media/document representation; file contents are never concatenated into
the text prompt. The option is repeatable. Relative paths are resolved from the
invocation directory. Supported formats are PDF, PNG, JPEG (`.jpg` or `.jpeg`),
GIF, and WEBP. Extensions are case-insensitive but required; unsupported and
extensionless files fail before contacting the provider. There is no lm-specific
size limit, so provider and model limits apply.

On a successful persistent turn, lm stores the exact bytes at
`.lm/attachments/<blake3>.<extension>` with private permissions and records a
path relative to `.lm`, MIME type, size, and BLAKE3 digest in the turn's
`log.jsonl` record. Reusing the same content and extension in any session in the
context reuses the existing file. Binary/base64 data is not stored in the log;
lm verifies and reloads referenced files when replaying history. Outside an lm
context, using `--attach` initializes the invocation directory as a context so
the attachment and completed turn have durable session storage. With `--btw`,
the file is sent only for that transient request and is neither copied nor
logged.

Provider/model support can be narrower than the accepted file set and is
reported as a provider error. Failed or interrupted turns are not appended;
an attachment copied immediately before a failed log update may remain as an
unreferenced content-addressed file.

## Sessions

A context has this shape:

```text
.lm/
  .gitignore
  config.toml
  config.local.toml  # gitignored personal model selection
  attachments/
    <blake3>.<extension>
  current -> sessions/550e8400-e29b-41d4-a716-446655440000
  sessions/
    550e8400-e29b-41d4-a716-446655440000/
      log.jsonl
      .lock
```

`lm init` creates empty `.lm/config.toml` and `.lm/config.local.toml` files and
creates `.lm/.gitignore` so personal model configuration, session logs, shared
attachment content, the current-session pointer, lock files, and atomic temporary
files stay out of version control. Images returned by `read` use the same private,
content-addressed attachment store. Each tool result records its attachment reference
in place of the image, not inline base64. Tool images use the extension
for their media type (`.jpg` for JPEG). On replay, lm checks their size limits
and hashes before restoring them to their original positions. The image limits do not apply to `--attach` files.
Project-owned configuration remains shareable: `.lm/config.toml` and an optional
`.lm/Containerfile` are not ignored.
Existing contexts must add `/config.local.toml` to `.lm/.gitignore` themselves;
ignore rules and old model settings are not automatically migrated.

Session IDs are random UUIDs. Logs contain a versioned header followed by completed turns. A turn stores the user prompt, final response, tool calls, tool results needed to reconstruct Rig history, and the provider and model selected for that turn. Older versions of `lm` cannot read turns whose provider names they do not recognize. Failed or interrupted turns, transient `--btw` requests, and one-shot requests outside a context do not add a turn record.

The model selection is resolved on every prompt, with `--model` taking precedence over `.lm/config.local.toml` and that file taking precedence over global configuration. It is parsed internally and recorded as separate `provider` and `model` values, but is **not pinned to a session**. History is currently replayed without truncation or summarization.

Session updates are locked and atomically replaced. Assistant text is displayed after each successful model response, before required persistence completes. An unknown or unsupported provider or an invalid request format is rejected before the current session can change. Once a new session is selected, it remains current if its invocation fails or is interrupted, but no failed turn is appended.

### Session format

New sessions use schema version 6 (Rig 0.47 message encoding plus attachment
and tool-image references). Schema-v5 sessions remain readable and are upgraded
to version 6 when a turn is appended. Other schema versions are rejected without
rewriting or deleting their logs; schema-v4 sessions require an older lm binary.

### LLM request retries

`lm` retries transient LLM request failures within the same agent run, including the initial request and requests after tool execution. Rig's structured error classification determines retryability: network and transport failures, truncated streams, HTTP 408, 425, 429, 5xx responses, and provider errors explicitly marked as transient are retried. Invalid requests, unsupported models or reasoning efforts, authentication and authorization failures, missing resources, refusals, and other permanent errors fail immediately. Retries preserve the request history and existing sandbox; completed tools are not replayed. Request retries do not consume the agent's model-turn budget.

There is no retry-count limit. Backoff starts at 1 second, doubles to a maximum delay of 60 seconds, and resets after each successful response. On interactive terminals, consecutive retries update a single stderr notice with the latest retry number, delay, and safe error category instead of adding new messages. Redirected output emits only the first notice per retry sequence, without terminal control codes. Permanent failures do not emit a retry notice or wait; press Ctrl-C to stop a retryable request or backoff wait and clean up the sandbox. Configuration, authentication setup, tool, and persistence failures are not covered by this policy.

Provider responses remain buffered before they reach the agent runner, so a failed attempt cannot mutate history or execute a tool. Text and tool-call construction are mirrored to the UI as they arrive, however: interrupted prose and unresolved tool cards remain visible in the interactive alternate screen while a prompt invocation runs, and a retried response starts below the failed attempt. Status and administrative subcommands remain on the primary screen. With redirected stderr, the same progress remains in the plain-text log. Only a successfully terminated stream is replayed into the runner and allowed to execute tools.

## Output contract

For an agent invocation:

- `stdout`: the completed final assistant response, written once after the final model stream succeeds. For interactive prompt sessions, it is written after application cleanup and after closing the alternate screen; reviewing completed output delays stdout delivery until dismissal, even when stdout is redirected. When stdout is an interactive terminal, the response is rendered as terminal Markdown (headings, emphasis, links, code, quotes, lists, and tables); redirected stdout retains the original Markdown.
- `stderr`: live provisional assistant prose, intermediate model turns, tool progress, retry notices, warnings, and errors. Interactive prompt progress is rendered in an alternate screen, which is left before the completed response is written to stdout; non-prompt commands stay on the primary screen. Provisional prompt output therefore does not remain underneath or get overlaid by the final answer. Redirected stderr retains the same progress as plain text without terminal control codes.
- After sandbox startup succeeds, `lm` shows a heading on terminal stderr before any agent progress. It shows the workspace root, session ID (or `none`), effective model, explicit reasoning effort, configured port forwards and bind mounts, whether workspace writes are allowed, and the absolute host paths of any attachments. It also shows a Markdown preview of the prompt after template expansion and editing. The preview is limited to the first 16 KiB, with a notice when shortened; the full prompt is still sent to the model. Forwarding entries describe the configured mappings, not whether the destination service is reachable. The heading is omitted if sandbox startup fails or stderr is redirected.
- On an interactive terminal, every tool call is shown immediately as a dark gray in-progress card before the provider stream ends. A running `bash` call adds its bounded stdout and stderr to the card; all cards turn green or red when execution succeeds or fails. Redirected stderr retains concise lifecycle summaries without terminal animation.
- With interactive stdin and stderr, the alternate screen retains the prompt's transcript for scrolling. While following, its footer shows an animated spinner and the elapsed time for the whole prompt run (for example, `⠋ 1m37s`). Use Up/`k` and Down/`j` for one row, Ctrl-U/Ctrl-D for half a screen, Ctrl-B/Ctrl-F or PgUp/PgDown for a full screen, `g` to jump to the beginning, `G` to jump to the end and resume following, or the mouse wheel/trackpad for three rows per wheel event. Terminal resizing reflows the transcript. Scrolling upward pauses following; scrolling back to the last actual output row resumes following automatically.
- If a prompt finishes while you are reviewing older output, its UI remains open after agent cleanup. Continue scrolling, then press Enter or `q` to exit and publish the final answer. Scrolling to the bottom after completion does not dismiss the UI. If you were already following output when it finished, it closes normally. Enter/`q` do not stop a running agent; Ctrl-C cancels it or exits completed review. Without interactive stdin and stderr, no keyboard/mouse capture or dismissal wait is enabled.
- Exit `0`: success.
- Exit `1`: configuration, provider, tool-loop, or persistence failure.
- Exit `2`: invalid CLI syntax.
- Exit `130`: interrupted invocation.

If an error occurs before the final model stream completes, stdout remains empty. Interactive progress disappears when lm restores the primary screen before reporting the error; redirected stderr retains any interrupted prose and unfinished-tool summaries. If persistence or cleanup fails after the final response was committed, stdout may already contain the complete response.

## Sandboxing and default tools

One Alpine microVM is created per prompt and shared by all tool calls in that prompt:

- `read`: bounded UTF-8 text reads with one-based line offsets, plus native PNG,
  JPEG, GIF, and WebP image results. Images are limited to 10 MiB each and
  32 MiB per agent turn. An image’s signature must match its extension; a mismatch
  returns a tool error. `offset` and `limit` apply only to text. PDFs are not
  supported by this tool (host files can still be supplied with `--attach`).
- `write`: atomically create or completely overwrite a file. Symlinks are followed and preserved within the guest filesystem.
- `edit`: atomically replace text that occurs exactly once (files up to 32 MiB). Symlinks are followed and preserved as with `write`.
- `bash`: run Alpine `/bin/sh -lc` with a timeout. The model receives stdout and
  stderr together in receive order, up to 2,000 lines and 50 KiB (51,200 UTF-8
  bytes) of command output per call. If either limit is exceeded, the result
  keeps the last complete lines that fit, or the end of the last line if that
  line alone is too large. A notice gives the retained line range and the full
  log path, or explains why the log could not be saved. Logs are available only
  during the current prompt, as writable scratch files under `/tmp/lm-bash-logs`
  in the guest. Full logs have a cumulative 64 MiB budget per prompt. Deleting
  or shrinking a saved log does not restore that budget. If the full log cannot
  be saved, a completed command still returns its tail and a notice. `lm` does
  not mount a host directory for these files. The path is reserved and cannot
  be used as a bind-mount target. Saving full logs uses `cat`, `mkdir`, `mktemp`,
  `mv`, and `rm` from the guest image (provided by default on Alpine).

Inside a context, its root is mounted read-only by default at `/workspace` in the guest, with the `.lm` control directory hidden behind an ephemeral mount. Outside a context, the invocation directory is mounted at `/workspace`. Relative paths and shell commands still run from the corresponding directory beneath `/workspace` where `lm` was invoked. With `-w` / `--write`, workspace changes persist on the host and are immediately visible across tools. All tools may access the guest filesystem, including through symlinks; isolation from unmounted host files is enforced by the sandbox. Other guest paths are isolated from the host and disappear when the VM stops, except for explicitly added bind mounts.

Pass `-w` / `--write` with a prompt to allow writes to `/workspace` for that invocation only. Without write permission, the mount rejects mutations from both shell commands and file tools, and the system prompt tells the agent to inspect rather than modify workspace files. Writable guest paths such as `/tmp` remain available for ephemeral scratch files; the hidden `.lm` mount remains separate from host control state. Workspace permissions do not affect session persistence or networking: host-side session history still persists normally unless `--btw` is used, and network policy is unchanged. `--write` can be combined with `--new`, `--btw`, `--model`, `--effort`, `-L`, and `-R`, but not with subcommands. Administrative subcommands such as `init`, `config set`, and `auth login` manage host-side state independently of workspace permissions.

Host environment variables, home directories, provider credentials, and global lm configuration are not forwarded or mounted automatically. Only bind paths whose contents you are willing to expose to the agent, even in read-only mode. Provider API and OAuth traffic remains in the host process. Alpine uses BusyBox by default, so host-installed commands are not automatically available in `bash`. Custom images must provide `/bin/sh` and `sync`.

Sandbox startup, image, mount, and network-policy errors fail the invocation without falling back to host execution. OCI image pulls are host-side provisioning and are not controlled by the guest allowlist. Ctrl-C and command timeouts terminate active guest processes before stopping the VM. Cleanup errors are printed as warnings on stderr but do not change an otherwise successful result.

## Limitations

- Unix is required for session symlinks and advisory locks.
- Microsandbox requires its local hardware-virtualization backend: Linux with KVM or macOS on Apple Silicon. Cloud backend profiles are rejected because lm requires a local host-workspace mount. The first use may need to pull the configured OCI image.
- Session history is unbounded and may eventually exceed a model's context window.
- Rig message serialization is part of the schema-v6 log format, so `rig-core` and `rig-agent` remain pinned and must be reviewed together before upgrading.
- Codex OAuth currently supports file credentials and device login, not Codex keyring storage.
