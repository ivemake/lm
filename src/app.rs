use std::{io::Write as _, num::NonZeroU32, path::Path};

use crate::cli::{AuthOperation, Command, ConfigOperation, PromptOptions, SandboxOptions};
use lm_core::{
    BindMounts, Cancellation, EventSink, InvocationSession,
    error::{Error, Result},
};
use lm_runtime::{self as agent, AgentRequest};
use lm_state::{
    config::{self, CODEX_PROVIDER, ConfigPaths, EffectiveSandboxConfig},
    context::{self, Context},
    history::Message,
    selection::{PendingSelection, SessionSelection},
    session::{self, Event, LockPolicy, PreparedAttachment, SessionWriteGuard},
};
use lm_terminal::{CommandOutput, SavedReply, SavedTurn};

impl SandboxOptions {
    fn resolve(
        &self,
        paths: &ConfigPaths,
        context: Option<&Context>,
    ) -> Result<(config::EffectiveConfig, config::SecretGrants)> {
        let mut effective = config::effective(paths, context)?;
        if let Some(network) = self.network {
            effective.sandbox.network = network;
        }
        let grants = effective.grants(&self.secrets)?;
        Ok((effective, grants))
    }

    fn validate_ports(&self) -> Result<()> {
        lm_core::validate_ports(&self.ports).map_err(Error::Message)?;
        lm_core::validate_remote_ports(&self.remote_ports).map_err(Error::Message)?;
        Ok(())
    }

    fn prepare_mounts(
        &self,
        cwd: &Path,
        workspace_root: &Path,
        initialize: bool,
    ) -> Result<BindMounts> {
        let mounts = BindMounts::prepare(&self.mounts, cwd, workspace_root, initialize)?;
        if !self.remote_ports.is_empty() {
            agent::validate_forward_staging(&mounts)?;
        }
        lm_state::selection::validate_mounts(workspace_root, &mounts)?;
        Ok(mounts)
    }
}

pub async fn exec(
    options: SandboxOptions,
    argv: &[String],
    cwd: &Path,
    paths: &ConfigPaths,
    cancellation: &Cancellation,
) -> Result<u8> {
    let context = context::discover(cwd)?;
    let workspace_root = workspace_root(context.as_ref(), cwd);
    let (effective, secrets) = options.resolve(paths, context.as_ref())?;
    options.validate_ports()?;
    let mounts = options.prepare_mounts(cwd, workspace_root, false)?;
    agent::exec(
        agent::SandboxStart {
            config: &effective.sandbox,
            secrets: &secrets,
            workspace_root,
            cwd,
            allow_writes: options.allow_writes,
            ports: &options.ports,
            remote_ports: &options.remote_ports,
            mounts: &mounts,
            skills: None,
        },
        argv,
        cancellation,
    )
    .await
}

pub async fn fork(
    context: &Context,
    session: Option<uuid::Uuid>,
    from: Option<isize>,
    turn: Option<isize>,
    edit: bool,
    cancellation: &Cancellation,
) -> Result<Option<(session::Fork, session::Draft)>> {
    let source = match session {
        Some(id) => session::open(context, id)?,
        None => shell_selection(context)?
            .ok_or(Error::NoCurrentSession)?
            .resume_for_prompt(cancellation)
            .await?
            .ok_or(Error::NoCurrentSession)?,
    };
    let (fork, draft) = source
        .lock_shared(cancellation)
        .await?
        .fork(from, turn, edit)?;
    if let Some(draft) = draft {
        return Ok(Some((fork, draft)));
    }
    let (created, pending) = create_new(context, fork, cancellation).await?;
    if let Some(pending) = pending {
        pending.publish()?;
    }
    crate::write_data(&format!("{}\n", created.id))?;
    Ok(None)
}

pub struct Invocation {
    pub edited_fork: Option<(session::Fork, Vec<PreparedAttachment>)>,
    context: Option<Context>,
    options: PromptOptions,
    prompt: String,
    sandbox: EffectiveSandboxConfig,
    secrets: config::SecretGrants,
    max_input_tokens: Option<NonZeroU32>,
}

impl Invocation {
    pub fn prepare(
        context: Option<Context>,
        mut options: PromptOptions,
        prompt: String,
        paths: &ConfigPaths,
    ) -> Result<Self> {
        let (effective, secrets) = options.sandbox.resolve(paths, context.as_ref())?;
        options.model = options.model.or(effective.model);
        if let Some(model) = &options.model {
            agent::validate_model_reference(model)?;
        }
        options.sandbox.validate_ports()?;
        let max_input_tokens = options
            .model
            .as_ref()
            .and_then(|model| effective.models.get(model))
            .map(|settings| settings.max_input_tokens);
        Ok(Self {
            edited_fork: None,
            context,
            options,
            prompt,
            sandbox: effective.sandbox,
            secrets,
            max_input_tokens,
        })
    }

    pub async fn execute(
        self,
        cwd: &Path,
        paths: &ConfigPaths,
        events: EventSink,
        cancellation: Cancellation,
    ) -> Result<CommandOutput> {
        if cancellation.is_cancelled() {
            return Err(Error::Interrupted);
        }
        let Self {
            edited_fork,
            context,
            options,
            prompt,
            sandbox,
            secrets,
            max_input_tokens,
        } = self;
        let workspace_root = workspace_root(context.as_ref(), cwd);
        let attachment_paths: Vec<_> = options
            .attachments
            .iter()
            .map(|path| cwd.join(path))
            .collect();
        let (fork, attachments) = match edited_fork {
            Some((fork, attachments)) => (Some(fork), attachments),
            None => (
                None,
                attachment_paths
                    .iter()
                    .map(|path| PreparedAttachment::read(path))
                    .collect::<Result<Vec<_>>>()?,
            ),
        };
        // Keep execution's existing validation order for direct prompts.
        let outside = context
            .is_none()
            .then(|| outside_context(&options))
            .transpose();
        let initialize = matches!(outside, Ok(Some(OutsideContext::Initialize)));
        let mounts = options
            .sandbox
            .prepare_mounts(cwd, workspace_root, initialize)?;
        let outside = outside?;
        let selection = options.model.as_ref().ok_or(Error::ModelNotConfigured)?;
        let project_prompt = load_project_prompt(workspace_root)?;
        let skills =
            lm_state::skills::prepare_with_mounts(paths, workspace_root, &mounts, &cancellation)
                .await?;
        if let Some(outside) = outside {
            outside.check_attachments()?;
        }
        // Attachments need durable storage; do not initialize until preflight passes.
        let initialized = if initialize {
            if options.new {
                shell_id()?;
            }
            Some(context::initialize(cwd)?)
        } else {
            None
        };
        let context = context.as_ref().or(initialized.as_ref());
        let prepared = prepare_session(context, &options, fork, &cancellation).await?;
        if cancellation.is_cancelled() {
            return Err(Error::Interrupted);
        }
        let (writer, history) = match prepared.guard {
            Some(guard) => {
                let (provider, model) = selection.parts();
                let (mut writer, history) =
                    guard.start(prompt.clone(), provider.into(), model.into(), &attachments)?;
                if let Some(pending) = prepared.pending
                    && let Err(error) = pending.publish()
                {
                    writer
                        .fail(session::FailureCategory::Selection)
                        .map_err(|settle| {
                            Error::Message(format!(
                                "{error}; also failed to settle invocation: {settle}"
                            ))
                        })?;
                    return Err(error);
                }
                (Some(writer), history)
            }
            None => (None, prepared.history),
        };

        let outcome = agent::run(AgentRequest {
            model: selection,
            max_input_tokens,
            workspace_root,
            cwd,
            sandbox: &sandbox,
            secrets: &secrets,
            effort: options.effort,
            allow_writes: options.sandbox.allow_writes,
            attachments: &attachments,
            ports: &options.sandbox.ports,
            remote_ports: &options.sandbox.remote_ports,
            mounts: &mounts,
            attachment_paths: &attachment_paths,
            session: prepared.session,
            history,
            writer,
            project_prompt: project_prompt.as_deref(),
            skills,
            prompt: &prompt,
            events,
            cancellation,
        })
        .await?;

        Ok(CommandOutput::Text(outcome.output))
    }
}

pub async fn execute_command(
    command: Command,
    cwd: &Path,
    paths: &ConfigPaths,
    events: &EventSink,
    cancellation: &Cancellation,
) -> Result<CommandOutput> {
    let text = match command {
        Command::Secret(crate::cli::SecretOperation::List) => {
            use std::fmt::Write as _;
            let definitions = config::load(&paths.global)?.secrets;
            let width = definitions
                .keys()
                .map(String::len)
                .max()
                .unwrap_or(0)
                .max(4);
            let env_width = definitions
                .iter()
                .map(|(name, definition)| definition.env_name(name).len())
                .max()
                .unwrap_or(0)
                .max(3);
            let mut out = format!("{:width$}  {:env_width$}  ALLOWED HOSTS\n", "NAME", "ENV");
            for (name, definition) in definitions {
                let env = definition.env_name(&name);
                writeln!(
                    out,
                    "{name:width$}  {env:env_width$}  {}",
                    definition.allow.join(", ")
                )
                .unwrap();
            }
            Ok(out)
        }
        Command::Init => {
            let initialized = context::initialize(cwd)?;
            Ok(format!(
                "initialized a context in {}/\n",
                initialized.lm_dir.display()
            ))
        }
        Command::History { full, session } => {
            let context = context::discover(cwd)?;
            return status(context.as_ref(), paths, session, cancellation, full).await;
        }
        Command::Show {
            turn,
            events,
            session,
        } => {
            return show(cwd, turn, events, session, cancellation).await;
        }
        Command::Skills => list_skills(cwd, paths, cancellation).await,
        Command::Templates => list_templates(cwd, paths, cancellation).await,
        Command::Sessions { all, limit } => sessions(cwd, all, limit, events, cancellation).await,
        Command::Switch { session_id } => {
            let context = context::discover(cwd)?.ok_or(Error::NoContext)?;
            let shell = shell_selection(&context)?.ok_or_else(|| Error::Message(
                "switching sessions requires shell integration (`lm shell init`); scripts can use `--session UUID`".into(),
            ))?;
            let switched = match session_id {
                Some(id) => {
                    shell.switch(id, LockPolicy::Wait, cancellation).await?;
                    Some(id)
                }
                None => switch_interactive(&context, shell, events, cancellation).await?,
            };
            if let Some(id) = switched {
                // The switch has already succeeded even if stderr is closed.
                let _ = writeln!(std::io::stderr(), "Switched to {id}");
            }
            Ok(String::new())
        }
        Command::Shell { .. } | Command::Exec { .. } | Command::Fork { .. } => {
            unreachable!("handled before terminal dispatch")
        }
        Command::Config(args) => {
            let context = if args.global {
                None
            } else {
                context::discover(cwd)?
            };
            match args.operation {
                ConfigOperation::Get { key } => {
                    let value = config::get(paths, context.as_ref(), args.global, &key)?;
                    Ok(format!("{value}\n"))
                }
                ConfigOperation::Set { key, value } => {
                    config::set_value(paths, context.as_ref(), args.global, &key, &value)?;
                    Ok(String::new())
                }
            }
        }
        Command::Auth(args) => match args.operation {
            AuthOperation::Login { provider } if provider == CODEX_PROVIDER => {
                tokio::select! {
                    result = lm_runtime::login_codex(events) => result?,
                    _ = cancellation.cancelled() => return Err(Error::Interrupted),
                }
                Ok("Codex login saved.\n".into())
            }
            AuthOperation::Login { provider } => Err(Error::Message(format!(
                "provider {provider:?} does not support OAuth login; expected `codex`"
            ))),
        },
    }?;
    Ok(CommandOutput::Text(text))
}

pub(crate) fn workspace_root<'a>(context: Option<&'a Context>, cwd: &'a Path) -> &'a Path {
    context.map_or(cwd, |context| context.root.as_path())
}

async fn list_skills(
    cwd: &Path,
    paths: &ConfigPaths,
    cancellation: &Cancellation,
) -> Result<String> {
    let context = context::discover(cwd)?;
    let root = workspace_root(context.as_ref(), cwd);
    let Some(skills) = lm_state::skills::prepare(paths, root, cancellation).await? else {
        return Ok("No skills found.\n".into());
    };
    let catalog = skills.catalog();
    let width = catalog
        .iter()
        .fold("NAME".len(), |width, skill| width.max(skill.name.len()));
    let mut output = format!("{:<width$}  DESCRIPTION\n", "NAME");
    for skill in catalog {
        let clean = lm_terminal::sanitize(&skill.description);
        let description = clean.split_whitespace().collect::<Vec<_>>().join(" ");
        output.push_str(&format!("{:<width$}  {description}\n", skill.name));
    }
    Ok(output)
}

async fn list_templates(
    cwd: &Path,
    paths: &ConfigPaths,
    cancellation: &Cancellation,
) -> Result<String> {
    let context = context::discover(cwd)?;
    let catalog = lm_state::templates::list(paths, context.as_ref(), cancellation).await?;
    if catalog.is_empty() {
        return Ok("No templates found.\n".into());
    }

    fn cell(text: &str, placeholder: &str) -> String {
        let clean = lm_terminal::sanitize(text);
        let line = clean.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            placeholder.into()
        } else {
            line
        }
    }

    let mut rows = vec![("NAME".into(), "ARGUMENT HINT".into(), "DESCRIPTION".into())];
    rows.extend(catalog.into_iter().map(|(name, meta)| {
        // Preserve spaces in callable names; escape control characters rather
        // than letting a filename inject a row or a terminal escape sequence.
        let name = if name.chars().any(char::is_control) {
            format!("{name:?}")
        } else {
            name
        };
        (
            name,
            cell(&meta.argument_hint, "(no argument hint)"),
            cell(&meta.description, "(no description)"),
        )
    }));
    let (mut name_width, mut hint_width) = (0, 0);
    for (name, hint, _) in &rows {
        name_width = name_width.max(lm_terminal::display_width(name));
        hint_width = hint_width.max(lm_terminal::display_width(hint));
    }
    let mut output = String::new();
    for (name, hint, description) in rows {
        for (value, width) in [(&name, name_width), (&hint, hint_width)] {
            output.push_str(value);
            output.extend(std::iter::repeat_n(
                ' ',
                width - lm_terminal::display_width(value) + 2,
            ));
        }
        output.push_str(&description);
        output.push('\n');
    }
    Ok(output)
}

async fn switch_interactive(
    context: &Context,
    shell: SessionSelection<'_>,
    events: &EventSink,
    cancellation: &Cancellation,
) -> Result<Option<uuid::Uuid>> {
    lm_terminal::require_session_terminal()?;
    let session::SessionListing {
        summaries,
        skipped_invalid,
        skipped_busy,
    } = session::list(context, LockPolicy::NoWait, cancellation).await?;
    if summaries.is_empty() && skipped_busy > 0 {
        warn_skipped_logs(events, skipped_invalid);
        return Err(Error::Message(
            "No sessions available. Try again when busy sessions finish.".into(),
        ));
    }

    // A stale selection must not prevent switching to a valid session.
    let current = shell.current().ok().flatten().map(|session| session.id);
    let now = chrono::Utc::now();
    let rows: Vec<_> = summaries
        .into_iter()
        .map(|summary| {
            let (count, _, unit) = elapsed_units(summary.updated_at, now);
            lm_terminal::SessionRow {
                age: format!("{count}{unit} ago"),
                current: current.as_deref() == Some(summary.id.as_str()),
                id: summary.id,
                prompt: summary
                    .first_prompt
                    .as_deref()
                    .map(single_line_prompt)
                    .unwrap_or_else(|| "(no invocations)".into()),
            }
        })
        .collect();
    let selection = lm_terminal::select_session(&rows, cancellation).await;

    // Report skipped logs after the selector restores the primary screen.
    warn_skipped_logs(events, skipped_invalid);
    if skipped_busy > 0 {
        events.emit(lm_core::ProgressEvent::Warning(format!(
            "skipped busy sessions: {skipped_busy}"
        )));
    }
    let Some(index) = selection? else {
        return Ok(None);
    };
    let id = session::parse_id(&rows[index].id).map_err(|e| Error::Message(e.into()))?;
    shell.switch(id, LockPolicy::NoWait, cancellation).await?;
    Ok(Some(id))
}

fn warn_skipped_logs(events: &EventSink, skipped_invalid: usize) {
    if skipped_invalid > 0 {
        let noun = if skipped_invalid == 1 { "log" } else { "logs" };
        events.emit(lm_core::ProgressEvent::Warning(format!(
            "skipped {skipped_invalid} session {noun}: unsupported format"
        )));
    }
}

async fn sessions(
    cwd: &Path,
    all: bool,
    limit: Option<std::num::NonZeroUsize>,
    events: &EventSink,
    cancellation: &Cancellation,
) -> Result<String> {
    let context = context::discover(cwd)?.ok_or(Error::NoContext)?;
    let session::SessionListing {
        summaries,
        skipped_invalid,
        ..
    } = session::list(&context, LockPolicy::Wait, cancellation).await?;
    // A stale or malformed selection must not prevent listing IDs for recovery.
    let current = selected(&context, None).ok().flatten().map(|s| s.id);
    warn_skipped_logs(events, skipped_invalid);
    let total = summaries.len();
    if total == 0 {
        return Ok("No sessions found.\n".into());
    }
    let shown = if all {
        total
    } else {
        total.min(limit.map_or(20, std::num::NonZeroUsize::get))
    };
    let now = chrono::Utc::now();
    let mut output = format!("  {:36}  {:15}  FIRST PROMPT\n", "SESSION ID", "UPDATED");
    for summary in summaries.iter().take(shown) {
        let marker = if current.as_deref() == Some(summary.id.as_str()) {
            '*'
        } else {
            ' '
        };
        let prompt = summary
            .first_prompt
            .as_deref()
            .map(history_excerpt)
            .unwrap_or_else(|| "(no invocations)".into());
        output.push_str(&format!(
            "{marker} {:36}  {:15}  {prompt}\n",
            summary.id,
            relative_time(summary.updated_at, now)
        ));
    }
    if !all && limit.is_none() && shown < total {
        output.push_str(&format!(
            "\nShowing {shown} of {total} sessions. Use --limit N or --all to show more.\n"
        ));
    }
    Ok(output)
}

fn relative_time(
    updated: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let (count, unit, _) = elapsed_units(updated, now);
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

fn elapsed_units(
    updated: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> (i64, &'static str, &'static str) {
    let seconds = now.signed_duration_since(updated).num_seconds().max(0);
    let (size, unit, short) = [
        (365 * 86400, "year", "y"),
        (30 * 86400, "month", "mo"),
        (7 * 86400, "week", "w"),
        (86400, "day", "d"),
        (3600, "hour", "h"),
        (60, "minute", "m"),
        (1, "second", "s"),
    ]
    .into_iter()
    .find(|(size, _, _)| seconds >= *size)
    .unwrap_or((1, "second", "s"));
    (seconds / size, unit, short)
}

async fn show(
    cwd: &Path,
    turn: Option<std::num::NonZeroUsize>,
    events: bool,
    id: Option<uuid::Uuid>,
    cancellation: &Cancellation,
) -> Result<CommandOutput> {
    let context = context::discover(cwd)?.ok_or(Error::NoContext)?;
    let current = selected(&context, id)?.ok_or(Error::NoCurrentSession)?;
    let guard = current.lock_shared(cancellation).await?;
    let log = guard.load()?;
    if log.invocations.is_empty() {
        return Err(Error::Message("current session has no invocations".into()));
    }
    let count = log.invocations.len();
    let id = turn.map_or(count, std::num::NonZeroUsize::get);
    let selected = log.invocations.into_iter().nth(id - 1).ok_or_else(|| {
        Error::Message(format!(
            "turn {id} not found in current session (available turns: 1..={count})"
        ))
    })?;
    if events {
        return Ok(format_events(&selected).into());
    }
    Ok(CommandOutput::Transcript {
        metadata: String::new(),
        turns: vec![saved_turn(selected)],
    })
}

async fn status(
    context: Option<&Context>,
    paths: &ConfigPaths,
    id: Option<uuid::Uuid>,
    cancellation: &Cancellation,
    full: bool,
) -> Result<CommandOutput> {
    let effective = config::effective(paths, context)?;
    let model = effective
        .model
        .as_ref()
        .map_or_else(|| "not configured".to_owned(), ToString::to_string);
    match context {
        None if id.is_some() => Err(Error::NoContext),
        None => Ok(format!("Session: none\nModel: {model}\nContext: none\n").into()),
        Some(context) => match selected(context, id)? {
            None => Ok(format!("Session: none\nModel: {model}\n").into()),
            Some(current) => {
                let guard = current.lock_shared(cancellation).await?;
                let log = guard.load()?;
                let mut output = format!(
                    "Session: {}\nModel: {model}\nStarted: {}\n",
                    log.id, log.created_at
                );
                if full {
                    return Ok(CommandOutput::Transcript {
                        metadata: output,
                        turns: log.invocations.into_iter().map(saved_turn).collect(),
                    });
                }
                if !log.invocations.is_empty() {
                    output.push('\n');
                    output.push_str(&format_session_history(&log.invocations));
                }
                Ok(output.into())
            }
        },
    }
}

const HISTORY_EXCERPT_WIDTH: usize = 100;

fn format_session_history(turns: &[session::Invocation]) -> String {
    use std::fmt::Write as _;

    let mut output = String::new();
    for turn in turns {
        if !output.is_empty() {
            output.push('\n');
        }
        let id = turn.id;
        let reply = turn
            .response()
            .map_or_else(|| format!("[{}]", turn.status()), history_excerpt);
        let indent = id.to_string().len() + 2;
        let _ = writeln!(
            output,
            "{id}  {}\n{:indent$}↳ {reply}",
            history_excerpt(&turn.prompt),
            ""
        );
    }
    output
}

fn saved_turn(turn: session::Invocation) -> SavedTurn {
    let reply = match turn.end {
        Some(session::InvocationEnd::Completed { response }) => SavedReply::Response(response),
        _ => SavedReply::Status(turn.status()),
    };
    SavedTurn {
        id: turn.id,
        prompt: turn.prompt,
        reply,
    }
}

fn format_events(turn: &session::Invocation) -> String {
    use lm_terminal::sanitize;
    use std::fmt::Write as _;

    let mut output = format!(
        "{}  User:\n{}\n\nModel: {}/{}\n",
        turn.id,
        sanitize(&turn.prompt),
        sanitize(&turn.provider),
        sanitize(&turn.model)
    );
    for event in &turn.events {
        match event {
            Event::Checkpoint { messages } => {
                for message in messages {
                    if let Message::Assistant(assistant) = message {
                        let text = assistant.text();
                        if !text.trim().is_empty() {
                            let _ = writeln!(output, "\nAssistant:\n{}", sanitize(&text));
                        }
                    }
                    for result in message.results() {
                        let _ = writeln!(
                            output,
                            "\nTool result for {:?} ({}):",
                            result.name.as_str(),
                            sanitize(&result.call.to_string())
                        );
                        for block in &result.content {
                            // Use the canonical results without opening attachments.
                            if let Some(text) = block.as_text() {
                                let _ = writeln!(output, "{}", sanitize(text));
                            } else if let Some(value) = block.as_json() {
                                let _ = writeln!(output, "{}", sanitize(&value.to_string()));
                            } else {
                                let _ = writeln!(output, "[media omitted]");
                            }
                        }
                    }
                }
            }
            Event::ToolIntent {
                dispatch_id,
                step,
                call_id,
                name,
                args,
            } => {
                let _ = writeln!(
                    output,
                    "\nTool intent {dispatch_id} (step {step}, call {call_id:?}): {name:?} {args}"
                );
            }
            Event::ToolOutcome {
                dispatch_id,
                outcome,
            } => {
                let _ = writeln!(output, "Tool outcome {dispatch_id}: {}", outcome.label());
            }
            Event::Compaction {
                prefix_len,
                summary,
                ..
            } => {
                let _ = writeln!(
                    output,
                    "\nContext summary (prefix length {prefix_len}):\n{}",
                    sanitize(summary)
                );
            }
            Event::InvocationStarted { .. } | Event::InvocationEnded { .. } => {
                unreachable!("replay projects lifecycle into invocation fields")
            }
        }
    }
    for (name, outcome) in turn.tools() {
        if outcome.is_none() {
            let _ = writeln!(output, "Tool {name:?}: outcome unknown");
        }
    }
    let _ = writeln!(output, "\nStatus: {}", turn.status());
    output
}

fn single_line_prompt(value: &str) -> String {
    let clean = lm_terminal::sanitize(value);
    let text = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return "(empty)".into();
    }
    text
}

fn history_excerpt(value: &str) -> String {
    let text = single_line_prompt(value);
    if lm_terminal::display_width(&text) <= HISTORY_EXCERPT_WIDTH {
        return text;
    }
    let mut remaining = HISTORY_EXCERPT_WIDTH - 3;
    let prefix = lm_terminal::clip_to_width(&text, &mut remaining);
    format!("{}...", prefix.trim_end())
}

fn shell_id() -> Result<Option<uuid::Uuid>> {
    let Some(value) = std::env::var_os("LM_SHELL_ID") else {
        return Ok(None);
    };
    value
        .to_str()
        .and_then(|s| session::parse_id(s).ok())
        .map(Some)
        .ok_or_else(|| Error::Message("LM_SHELL_ID must be a full hyphenated UUID".into()))
}

fn shell_selection(context: &Context) -> Result<Option<SessionSelection<'_>>> {
    shell_id()?
        .map(|id| SessionSelection::new(context, id))
        .transpose()
}

fn selected(context: &Context, id: Option<uuid::Uuid>) -> Result<Option<session::Session>> {
    if let Some(id) = id {
        return session::open(context, id).map(Some);
    }
    match shell_selection(context)? {
        Some(shell) => shell.current(),
        None => Ok(None),
    }
}

enum OutsideContext {
    OneShot,
    Initialize,
    AttachmentsNeedSession,
}

impl OutsideContext {
    fn check_attachments(self) -> Result<()> {
        match self {
            Self::OneShot | Self::Initialize => Ok(()),
            Self::AttachmentsNeedSession => Err(Error::Message(
                "no current session; pass `--new` or `--detached` \
                 to use attachments outside an lm context"
                    .into(),
            )),
        }
    }
}

fn outside_context(options: &PromptOptions) -> Result<OutsideContext> {
    if !options.attachments.is_empty() && (options.new || options.detached) {
        Ok(OutsideContext::Initialize)
    } else if options.new || options.detached || options.btw || options.session.is_some() {
        Err(Error::NoContext)
    } else if options.attachments.is_empty() {
        Ok(OutsideContext::OneShot)
    } else {
        Ok(OutsideContext::AttachmentsNeedSession)
    }
}

/// Check what the command line requires without creating or locking a conversation.
pub(crate) async fn preflight_composition(
    context: Option<&Context>,
    options: &PromptOptions,
    cancellation: &Cancellation,
) -> Result<()> {
    if cancellation.is_cancelled() {
        return Err(Error::Interrupted);
    }
    match context {
        Some(context) => match resolve_prompt_session(context, options, cancellation).await? {
            PromptSession::New | PromptSession::Detached => session::validate_store(context)?,
            PromptSession::ReadOnly(current) => current.check_log_header(false)?,
            PromptSession::Resume(current) => current.check_log_header(true)?,
        },
        None => outside_context(options)?.check_attachments()?,
    }
    if options.new {
        // Check the identity without opening selection storage: --new can replace a bad selection.
        shell_id()?;
    }
    Ok(())
}

enum PromptSession {
    ReadOnly(session::Session),
    Resume(session::Session),
    New,
    Detached,
}

async fn resolve_prompt_session(
    context: &Context,
    options: &PromptOptions,
    cancellation: &Cancellation,
) -> Result<PromptSession> {
    if options.btw {
        return selected(context, options.session)?
            .map(PromptSession::ReadOnly)
            .ok_or(Error::NoCurrentSession);
    }
    if let Some(id) = options.session {
        return session::open(context, id).map(PromptSession::Resume);
    }
    if options.detached {
        return Ok(PromptSession::Detached);
    }
    if options.new {
        return Ok(PromptSession::New);
    }
    if let Some(shell) = shell_selection(context)? {
        return shell
            .resume_for_prompt(cancellation)
            .await?
            .map(PromptSession::Resume)
            .ok_or_else(|| {
                Error::Message(
                    "no current session; use `lm --new` to start one, \
                     or run `lm sessions` and `lm switch UUID` to resume"
                        .into(),
                )
            });
    }
    Err(Error::Message(
        "no current session; use `lm --new` to start one, \
         or run `lm sessions` and pass `--session UUID` to resume"
            .into(),
    ))
}

struct PreparedSession {
    pending: Option<PendingSelection>,
    session: Option<InvocationSession>,
    guard: Option<SessionWriteGuard>,
    history: Vec<Message>,
}

fn load_project_prompt(workspace_root: &Path) -> Result<Option<String>> {
    let path = workspace_root.join("AGENTS.md");
    match std::fs::read_to_string(&path) {
        Ok(prompt) => Ok(Some(prompt)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::io("read", path, error)),
    }
}

async fn create_new(
    context: &Context,
    fork: session::Fork,
    cancellation: &Cancellation,
) -> Result<(session::Session, Option<PendingSelection>)> {
    match shell_selection(context)? {
        Some(shell) => {
            let (created, pending) = shell.create_fork(fork, cancellation).await?;
            Ok((created, Some(pending)))
        }
        None => Ok((
            session::create_fork(context, fork, cancellation).await?,
            None,
        )),
    }
}

async fn prepare_session(
    context: Option<&Context>,
    options: &PromptOptions,
    fork: Option<session::Fork>,
    cancellation: &Cancellation,
) -> Result<PreparedSession> {
    let Some(context) = context else {
        return Ok(PreparedSession {
            session: None,
            pending: None,
            guard: None,
            history: Vec::new(),
        });
    };
    let resolved = resolve_prompt_session(context, options, cancellation).await?;
    let (current, created, pending) = match resolved {
        PromptSession::ReadOnly(current) => {
            let guard = current.lock_shared(cancellation).await?;
            let history = guard.history()?;
            return Ok(PreparedSession {
                session: Some(InvocationSession {
                    id: current.id,
                    created: false,
                }),
                pending: None,
                guard: None,
                history,
            });
        }
        PromptSession::Resume(current) => (current, false, None),
        PromptSession::Detached => (session::create(context, cancellation).await?, true, None),
        PromptSession::New => {
            let (current, pending) =
                create_new(context, fork.unwrap_or_default(), cancellation).await?;
            (current, true, pending)
        }
    };
    let guard = current.lock_exclusive(cancellation).await?;
    Ok(PreparedSession {
        session: Some(InvocationSession {
            id: current.id,
            created,
        }),
        pending,
        guard: Some(guard),
        history: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_override_is_per_invocation() {
        use config::NetworkMode;
        let dir = tempfile::tempdir().unwrap();
        let paths = ConfigPaths {
            global: dir.path().join("config.toml"),
        };
        config::set_value(&paths, None, true, "sandbox.network", "public").unwrap();
        for (network, expected) in [
            (Some(NetworkMode::None), NetworkMode::None),
            (None, NetworkMode::Public),
        ] {
            let options = PromptOptions {
                sandbox: crate::cli::SandboxOptions {
                    network,
                    ..Default::default()
                },
                ..Default::default()
            };
            let invocation = Invocation::prepare(None, options, "prompt".into(), &paths).unwrap();
            assert_eq!(invocation.sandbox.network, expected);
        }
    }

    fn turn(id: usize, prompt: &str, response: &str) -> session::Invocation {
        session::Invocation {
            id,
            provider: "openai".into(),
            model: "test-model".into(),
            prompt: prompt.into(),
            attachments: Vec::new(),
            events: Vec::new(),
            end: Some(session::InvocationEnd::Completed {
                response: response.into(),
            }),
        }
    }

    #[test]
    fn uses_the_ceiling_for_the_final_model_selection() {
        use lm_state::config::ModelSelection;

        let temp = tempfile::tempdir().unwrap();
        let paths = ConfigPaths {
            global: temp.path().join("global.toml"),
        };
        std::fs::write(
            &paths.global,
            r#"
model = "openai/global"
[models."openai/global"]
max_input_tokens = 40000
[models."ollama/qwen3:4b"]
max_input_tokens = 8000
[models."openrouter/org/model"]
max_input_tokens = 100000
[models."openai/openai:private"]
max_input_tokens = 5000
"#,
        )
        .unwrap();
        let context = context::initialize(temp.path()).unwrap();
        std::fs::write(
            context.local_config_path(),
            "model = \"openrouter/org/model\"\n",
        )
        .unwrap();

        for (context, selected, expected) in [
            (None, None, Some(40_000)),
            (Some(context.clone()), None, Some(100_000)),
            (Some(context.clone()), Some("ollama/qwen3:4b"), Some(8_000)),
            (
                Some(context.clone()),
                Some("openai/openai:private"),
                Some(5_000),
            ),
            (Some(context), Some("openai/private"), None),
        ] {
            let options = PromptOptions {
                model: selected.map(|model| ModelSelection::parse(model).unwrap()),
                ..PromptOptions::default()
            };
            let invocation = Invocation::prepare(context, options, "hello".into(), &paths).unwrap();
            assert_eq!(invocation.max_input_tokens.map(NonZeroU32::get), expected);
        }
    }

    #[tokio::test]
    async fn only_persistent_prompts_keep_the_session_locked() {
        let temp = tempfile::tempdir().unwrap();
        let context = context::initialize(temp.path()).unwrap();
        let cancellation = Cancellation::new();
        let ephemeral = prepare_session(None, &PromptOptions::default(), None, &cancellation)
            .await
            .unwrap();
        assert!(ephemeral.guard.is_none());
        assert_eq!(ephemeral.session, None);
        assert!(ephemeral.history.is_empty());

        let persistent = prepare_session(
            Some(&context),
            &PromptOptions {
                detached: true,
                ..Default::default()
            },
            None,
            &cancellation,
        )
        .await
        .unwrap();
        let id = session::parse_id(&persistent.session.as_ref().unwrap().id).unwrap();
        let current = session::open(&context, id).unwrap();
        assert_eq!(
            persistent.session,
            Some(InvocationSession {
                id: current.id.clone(),
                created: true,
            })
        );
        assert!(
            tokio::time::timeout(
                std::time::Duration::ZERO,
                current.lock_shared(&cancellation)
            )
            .await
            .is_err()
        );
        let messages = vec![Message::user("hello")];
        let (mut writer, _) = persistent
            .guard
            .unwrap()
            .start("hello".into(), "openai".into(), "test".into(), &[])
            .unwrap();
        writer.complete([], "world".into()).unwrap();
        drop(writer);

        let read_only = prepare_session(
            Some(&context),
            &PromptOptions {
                session: Some(id),
                btw: true,
                ..Default::default()
            },
            None,
            &cancellation,
        )
        .await
        .unwrap();
        assert!(read_only.guard.is_none());
        assert_eq!(
            read_only.session,
            Some(InvocationSession {
                id: current.id.clone(),
                created: false,
            })
        );
        assert_eq!(read_only.history, messages);
        assert!(
            tokio::time::timeout(
                std::time::Duration::ZERO,
                current.lock_exclusive(&cancellation)
            )
            .await
            .unwrap()
            .is_ok()
        );
    }

    #[tokio::test]
    async fn only_the_prompt_that_creates_a_session_marks_it_new() {
        let temp = tempfile::tempdir().unwrap();
        let context = context::initialize(temp.path()).unwrap();
        let cancellation = Cancellation::new();
        let first = prepare_session(
            Some(&context),
            &PromptOptions {
                detached: true,
                ..Default::default()
            },
            None,
            &cancellation,
        )
        .await
        .unwrap();
        let first_session = first.session.unwrap();
        assert!(first_session.created);
        // Simulate an invocation ending without saving a turn.
        drop(first.guard);

        let id = session::parse_id(&first_session.id).unwrap();
        let reused = prepare_session(
            Some(&context),
            &PromptOptions {
                session: Some(id),
                ..Default::default()
            },
            None,
            &cancellation,
        )
        .await
        .unwrap();
        assert!(reused.history.is_empty());
        assert_eq!(
            reused.session,
            Some(InvocationSession {
                id: first_session.id.clone(),
                created: false,
            })
        );
        drop(reused.guard);

        let forced = prepare_session(
            Some(&context),
            &PromptOptions {
                detached: true,
                ..Default::default()
            },
            None,
            &cancellation,
        )
        .await
        .unwrap();
        let forced_session = forced.session.unwrap();
        assert!(forced_session.created);
        assert_ne!(forced_session.id, first_session.id);
    }

    #[test]
    fn project_prompt_is_optional_and_preserved_exactly() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        assert_eq!(load_project_prompt(temp.path()).unwrap(), None);

        let contents = "  # Project rules\n\nKeep this spacing.\n";
        std::fs::write(temp.path().join("AGENTS.md"), contents).unwrap();
        assert_eq!(
            load_project_prompt(temp.path()).unwrap().as_deref(),
            Some(contents)
        );
    }

    #[test]
    fn invalid_project_prompt_reports_its_path() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let path = temp.path().join("AGENTS.md");
        std::fs::write(&path, [0xff]).unwrap();

        let error = load_project_prompt(temp.path()).unwrap_err().to_string();
        assert!(error.contains("read"));
        assert!(error.contains(path.to_str().unwrap()));
    }

    #[test]
    fn relative_times_use_whole_units_and_clamp_future_dates() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        for (seconds, expected) in [
            (-100, "0 seconds ago"),
            (0, "0 seconds ago"),
            (1, "1 second ago"),
            (59, "59 seconds ago"),
            (60, "1 minute ago"),
            (119, "1 minute ago"),
            (120, "2 minutes ago"),
            (3599, "59 minutes ago"),
            (3600, "1 hour ago"),
            (86399, "23 hours ago"),
            (86400, "1 day ago"),
            (7 * 86400 - 1, "6 days ago"),
            (7 * 86400, "1 week ago"),
            (30 * 86400 - 1, "4 weeks ago"),
            (30 * 86400, "1 month ago"),
            (365 * 86400 - 1, "12 months ago"),
            (365 * 86400, "1 year ago"),
            (2 * 365 * 86400, "2 years ago"),
        ] {
            assert_eq!(
                relative_time(now - chrono::Duration::seconds(seconds), now),
                expected
            );
        }
        assert_eq!(
            relative_time(now - chrono::Duration::milliseconds(999), now),
            "0 seconds ago"
        );
    }

    #[test]
    fn events_show_sanitized_compaction_summary() {
        let mut invocation = turn(1, "question", "answer");
        invocation.events.push(
            serde_json::from_value(serde_json::json!({
                "type": "compaction", "version": 1, "through": {"seq": 2, "index": 0},
                "prefix_len": 3, "summary": "saved progress\u{1b}[2J"
            }))
            .unwrap(),
        );
        let output = format_events(&invocation);
        assert!(output.contains("Context summary (prefix length 3):\nsaved progress"));
        assert!(!output.contains('\u{1b}'));
    }

    #[test]
    fn session_history_matches_example() {
        let turns = [
            turn(
                1,
                "Draft a plan: implement XYZ",
                "Plan: modify parser, dispatcher, tests...",
            ),
            turn(2, "Implement the plan", "Implemented parser support and..."),
            turn(3, "Fix the failing test", "Fixed the fixture..."),
        ];
        assert_eq!(
            format_session_history(&turns),
            concat!(
                "1  Draft a plan: implement XYZ\n",
                "   ↳ Plan: modify parser, dispatcher, tests...\n\n",
                "2  Implement the plan\n",
                "   ↳ Implemented parser support and...\n\n",
                "3  Fix the failing test\n",
                "   ↳ Fixed the fixture...\n",
            )
        );
    }

    #[test]
    fn session_history_handles_empty_single_and_multi_digit_ids() {
        assert_eq!(format_session_history(&[]), "");
        let turns: Vec<_> = (1..=10).map(|id| turn(id, "hello", "world")).collect();
        assert_eq!(
            format_session_history(&turns[..1]),
            "1  hello\n   ↳ world\n"
        );
        assert!(
            format_session_history(&turns)
                .ends_with("9  hello\n   ↳ world\n\n10  hello\n    ↳ world\n")
        );
    }

    #[test]
    fn excerpts_normalize_whitespace_and_sanitize_terminal_controls() {
        assert_eq!(
            history_excerpt(" \n hello\tworld\r\n again  "),
            "hello world again"
        );
        assert_eq!(
            history_excerpt("\x1b[31mred\x1b[0m\x07 \x1b]0;title\x07text"),
            "red text"
        );
        assert_eq!(history_excerpt("\n \t\x00"), "(empty)");
        assert_eq!(history_excerpt(""), "(empty)");
    }

    #[test]
    fn excerpts_truncate_only_when_over_display_width_limit() {
        for length in [99, 100] {
            assert_eq!(history_excerpt(&"a".repeat(length)), "a".repeat(length));
        }
        assert_eq!(
            history_excerpt(&"a".repeat(101)),
            format!("{}...", "a".repeat(97))
        );
        assert_eq!(
            history_excerpt(&"👩‍💻".repeat(51)),
            format!("{}...", "👩‍💻".repeat(48))
        );
        assert_eq!(history_excerpt(&"界".repeat(50)), "界".repeat(50));
        assert_eq!(
            history_excerpt(&"界".repeat(51)),
            format!("{}...", "界".repeat(48))
        );
        assert_eq!(
            history_excerpt(&"e\u{301}".repeat(101)),
            format!("{}...", "e\u{301}".repeat(97))
        );
    }
}
