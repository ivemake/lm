use std::path::Path;

use crate::cli::{AuthOperation, Cli, Command, ConfigOperation};
use lm_core::{
    Cancellation, EventSink, PortMapping, ReasoningEffort, RemotePortMapping,
    error::{Error, Result},
    validate_ports, validate_remote_ports,
};
use lm_runtime::{self as agent, AgentRequest};
use lm_state::{
    config::{self, ConfigPaths, ModelSelection},
    context::{self, Context},
    history::Message,
    session::{self, PreparedAttachment, SessionWriteGuard, Turn},
};

pub async fn execute(
    cli: Cli,
    cwd: &Path,
    paths: &ConfigPaths,
    events: EventSink,
    cancellation: Cancellation,
) -> Result<String> {
    if let Some(command) = cli.command {
        if cli.new
            || cli.btw
            || cli.model.is_some()
            || cli.effort.is_some()
            || cli.allow_writes
            || !cli.attachments.is_empty()
            || !cli.ports.is_empty()
            || !cli.remote_ports.is_empty()
            || cli.prompt.is_some()
        {
            return Err(Error::Message(
                "--new, --btw, --model, --effort, --write, --attach, -L, -R, and PROMPT cannot be used with a subcommand"
                    .into(),
            ));
        }
        return execute_command(command, cwd, paths, &events, &cancellation).await;
    }

    validate_ports(&cli.ports).map_err(Error::Message)?;
    validate_remote_ports(&cli.remote_ports).map_err(Error::Message)?;
    let mut context = context::discover(cwd)?;
    match cli.prompt {
        None => {
            if cli.new
                || cli.btw
                || cli.model.is_some()
                || cli.effort.is_some()
                || cli.allow_writes
                || !cli.attachments.is_empty()
                || !cli.ports.is_empty()
                || !cli.remote_ports.is_empty()
            {
                return Err(Error::Message(
                    "--new, --btw, --model, --effort, --write, --attach, -L, and -R require a prompt".into(),
                ));
            }
            status(context.as_ref(), paths, &cancellation, false).await
        }
        Some(prompt) => {
            let prompt = if cli.template {
                let expanded = lm_state::templates::resolve(
                    paths,
                    context.as_ref(),
                    &prompt,
                    &cli.template_args,
                )?;
                if expanded.trim().is_empty() && cli.attachments.is_empty() {
                    return Err(Error::Message(format!(
                        "template {prompt:?} expanded to a blank prompt and no attachments were supplied"
                    )));
                }
                expanded
            } else {
                prompt
            };
            let attachments = cli
                .attachments
                .iter()
                .map(|path| {
                    let path = if path.is_absolute() {
                        path.clone()
                    } else {
                        cwd.join(path)
                    };
                    PreparedAttachment::read(&path)
                })
                .collect::<Result<Vec<_>>>()?;
            // An attachment needs a durable session directory. Outside an
            // existing context, the invocation directory becomes a project.
            if context.is_none() && !attachments.is_empty() && !cli.btw {
                context = Some(context::initialize(cwd)?);
            }
            run_prompt(PromptRequest {
                context: context.as_ref(),
                paths,
                cwd,
                prompt: &prompt,
                new: cli.new,
                btw: cli.btw,
                model: cli.model,
                effort: cli.effort.map(Into::into),
                allow_writes: cli.allow_writes,
                attachments: &attachments,
                ports: &cli.ports,
                remote_ports: &cli.remote_ports,
                events: &events,
                cancellation,
            })
            .await
        }
    }
}

async fn execute_command(
    command: Command,
    cwd: &Path,
    paths: &ConfigPaths,
    events: &EventSink,
    cancellation: &Cancellation,
) -> Result<String> {
    match command {
        Command::Init => {
            let initialized = context::initialize(cwd)?;
            Ok(format!(
                "initialized a context in {}/\n",
                initialized.lm_dir.display()
            ))
        }
        Command::History { full } => {
            let context = context::discover(cwd)?;
            status(context.as_ref(), paths, cancellation, full).await
        }
        Command::Show { turn } => show(cwd, turn, cancellation).await,
        Command::Skills => list_skills(cwd, paths, cancellation).await,
        Command::Templates => list_templates(cwd, paths, cancellation).await,
        Command::Sessions { all, limit } => sessions(cwd, all, limit, cancellation).await,
        Command::Switch { session_id } => {
            let context = context::discover(cwd)?.ok_or(Error::NoContext)?;
            let selected = session::switch(&context, &session_id, cancellation).await?;
            Ok(format!("Switched to session {}.\n", selected.id))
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
            AuthOperation::Login { provider } if provider == "codex" => {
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
    }
}

fn workspace_root<'a>(context: Option<&'a Context>, cwd: &'a Path) -> &'a Path {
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

async fn sessions(
    cwd: &Path,
    all: bool,
    limit: Option<std::num::NonZeroUsize>,
    cancellation: &Cancellation,
) -> Result<String> {
    let context = context::discover(cwd)?.ok_or(Error::NoContext)?;
    let summaries = session::list(&context, cancellation).await?;
    let current = session::current(&context)?;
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
        let marker = if current
            .as_ref()
            .is_some_and(|session| session.id == summary.id)
        {
            '*'
        } else {
            ' '
        };
        let prompt = summary
            .first_prompt
            .as_deref()
            .map(history_excerpt)
            .unwrap_or_else(|| "(no turns)".into());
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
    let seconds = now.signed_duration_since(updated).num_seconds().max(0);
    let (size, unit) = [
        (365 * 86400, "year"),
        (30 * 86400, "month"),
        (7 * 86400, "week"),
        (86400, "day"),
        (3600, "hour"),
        (60, "minute"),
        (1, "second"),
    ]
    .into_iter()
    .find(|(size, _)| seconds >= *size)
    .unwrap_or((1, "second"));
    let count = seconds / size;
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

async fn show(
    cwd: &Path,
    turn: Option<std::num::NonZeroUsize>,
    cancellation: &Cancellation,
) -> Result<String> {
    let context = context::discover(cwd)?.ok_or(Error::NoContext)?;
    let current = session::current(&context)?.ok_or(Error::NoCurrentSession)?;
    let guard = current.lock_shared(cancellation).await?;
    let log = guard.load()?;
    if log.turns.is_empty() {
        return Err(Error::Message(
            "current session has no completed turns".into(),
        ));
    }
    let id = turn.map_or(log.turns.len(), std::num::NonZeroUsize::get);
    let selected = log.turns.get(id - 1).ok_or_else(|| {
        Error::Message(format!(
            "turn {id} not found in current session (available turns: 1..={})",
            log.turns.len()
        ))
    })?;
    let mut output = String::new();
    append_full_turn(&mut output, id, selected);
    Ok(output)
}

async fn status(
    context: Option<&Context>,
    paths: &ConfigPaths,
    cancellation: &Cancellation,
    full: bool,
) -> Result<String> {
    let effective = config::effective(paths, context)?;
    let model = effective
        .model
        .as_ref()
        .map_or_else(|| "not configured".to_owned(), ToString::to_string);
    match context {
        None => Ok(format!("Session: none\nModel: {model}\nContext: none\n")),
        Some(context) => match session::current(context)? {
            None => Ok(format!("Session: none\nModel: {model}\n")),
            Some(current) => {
                let guard = current.lock_shared(cancellation).await?;
                let log = guard.load()?;
                let mut output = format!(
                    "Session: {}\nModel: {model}\nStarted: {}\n",
                    log.id, log.created_at
                );
                if !log.turns.is_empty() {
                    output.push('\n');
                    output.push_str(&if full {
                        format_full_session_history(&log.turns)
                    } else {
                        format_session_history(&log.turns)
                    });
                }
                Ok(output)
            }
        },
    }
}

const HISTORY_EXCERPT_WIDTH: usize = 100;

fn format_session_history(turns: &[Turn]) -> String {
    let mut output = String::new();
    for (index, turn) in turns.iter().enumerate() {
        if index > 0 {
            output.push('\n');
        }
        // Logs only append completed turns, so their one-based positions are
        // stable session-local IDs.
        let id = (index + 1).to_string();
        output.push_str(&format!(
            "{id}  {}\n{}↳ {}\n",
            history_excerpt(&turn.prompt),
            " ".repeat(id.len() + 2),
            history_excerpt(&turn.response),
        ));
    }
    output
}

fn format_full_session_history(turns: &[Turn]) -> String {
    let mut output = String::new();
    for (index, turn) in turns.iter().enumerate() {
        if index > 0 {
            output.push('\n');
        }
        append_full_turn(&mut output, index + 1, turn);
    }
    output
}

fn append_full_turn(output: &mut String, id: usize, turn: &Turn) {
    let id = id.to_string();
    // Provider messages include tools and intermediate prose. Only the
    // saved prompt and final response belong in the displayed transcript.
    output.push_str(&format!("{id}  User:\n"));
    append_full_history_body(output, &turn.prompt);
    output.push_str(&format!("\n{}Assistant:\n", " ".repeat(id.len() + 2)));
    append_full_history_body(output, &turn.response);
}

fn append_full_history_body(output: &mut String, value: &str) {
    let clean = lm_terminal::sanitize(value);
    output.push_str(if clean.is_empty() { "(empty)" } else { &clean });
    if !clean.ends_with('\n') {
        output.push('\n');
    }
}

fn history_excerpt(value: &str) -> String {
    use unicode_width::UnicodeWidthChar;

    let clean = lm_terminal::sanitize(value);
    let text = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return "(empty)".into();
    }
    if lm_terminal::display_width(&text) <= HISTORY_EXCERPT_WIDTH {
        return text;
    }
    let mut excerpt = String::new();
    let mut width = 0;
    for character in text.chars() {
        let character_width = character.width().unwrap_or(0);
        if width + character_width > HISTORY_EXCERPT_WIDTH - 3 {
            break;
        }
        excerpt.push(character);
        width += character_width;
    }
    excerpt.truncate(excerpt.trim_end().len());
    excerpt.push_str("...");
    excerpt
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionMode {
    Ephemeral,
    ReadOnlyHistory,
    Persist,
}

struct PreparedSession {
    mode: SessionMode,
    guard: Option<SessionWriteGuard>,
    history: Vec<Message>,
}

struct PromptRequest<'a> {
    context: Option<&'a Context>,
    paths: &'a ConfigPaths,
    cwd: &'a Path,
    prompt: &'a str,
    new: bool,
    btw: bool,
    model: Option<ModelSelection>,
    effort: Option<ReasoningEffort>,
    allow_writes: bool,
    attachments: &'a [PreparedAttachment],
    ports: &'a [PortMapping],
    remote_ports: &'a [RemotePortMapping],
    events: &'a EventSink,
    cancellation: Cancellation,
}

fn load_project_prompt(workspace_root: &Path) -> Result<Option<String>> {
    let path = workspace_root.join("AGENTS.md");
    match std::fs::read_to_string(&path) {
        Ok(prompt) => Ok(Some(prompt)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::io("read", path, error)),
    }
}

fn resolve_model(
    override_model: Option<ModelSelection>,
    configured_model: Option<ModelSelection>,
) -> Result<ModelSelection> {
    override_model
        .or(configured_model)
        .ok_or(Error::ModelNotConfigured)
}

async fn run_prompt(request: PromptRequest<'_>) -> Result<String> {
    let PromptRequest {
        context,
        paths,
        cwd,
        prompt,
        new,
        btw,
        model,
        effort,
        allow_writes,
        attachments,
        ports,
        remote_ports,
        events,
        cancellation,
    } = request;
    if (new || btw) && context.is_none() {
        return Err(Error::NoContext);
    }
    let effective = config::effective(paths, context)?;
    let selection = resolve_model(model, effective.model)?;
    let workspace_root = workspace_root(context, cwd);
    let project_prompt = load_project_prompt(workspace_root)?;
    let skills = lm_state::skills::prepare(paths, workspace_root, &cancellation).await?;
    let prepared = prepare_session(context, new, btw, &cancellation).await?;
    let started_at = session::now();

    let outcome = agent::run(AgentRequest {
        provider: selection.provider,
        model: &selection.model,
        workspace_root,
        cwd,
        sandbox: &effective.sandbox,
        effort,
        allow_writes,
        attachments,
        ports,
        remote_ports,
        history: prepared.history,
        project_prompt: project_prompt.as_deref(),
        skills,
        prompt,
        events: events.clone(),
        cancellation,
    })
    .await?;

    if prepared.mode == SessionMode::Persist {
        let guard = prepared
            .guard
            .expect("persist mode owns an exclusive session guard");
        let attachment_refs = guard.store_attachments(attachments)?;
        let messages = guard.store_messages(outcome.messages)?;
        guard.append(Turn {
            started_at,
            completed_at: session::now(),
            provider: selection.provider,
            model: selection.model,
            prompt: prompt.to_owned(),
            attachments: attachment_refs,
            response: outcome.output.clone(),
            messages,
        })?;
    }
    Ok(outcome.output)
}

async fn prepare_session(
    context: Option<&Context>,
    new: bool,
    btw: bool,
    cancellation: &Cancellation,
) -> Result<PreparedSession> {
    let Some(context) = context else {
        return Ok(PreparedSession {
            mode: SessionMode::Ephemeral,
            guard: None,
            history: Vec::new(),
        });
    };
    if btw {
        let current = session::current(context)?.ok_or(Error::NoCurrentSession)?;
        let guard = current.lock_shared(cancellation).await?;
        let stored = guard.history()?;
        drop(guard);
        return Ok(PreparedSession {
            mode: SessionMode::ReadOnlyHistory,
            guard: None,
            history: stored,
        });
    }

    let current = if new {
        session::create_current(context, cancellation).await?
    } else {
        session::current_or_create(context, cancellation).await?
    };
    let guard = current.lock_exclusive(cancellation).await?;
    let stored = guard.history()?;
    Ok(PreparedSession {
        mode: SessionMode::Persist,
        guard: Some(guard),
        history: stored,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(prompt: &str, response: &str) -> Turn {
        Turn {
            started_at: String::new(),
            completed_at: String::new(),
            provider: config::Provider::Openai,
            model: "test-model".into(),
            prompt: prompt.into(),
            attachments: Vec::new(),
            response: response.into(),
            messages: Default::default(),
        }
    }

    #[test]
    fn prompt_model_override_wins_without_changing_the_configured_selection() {
        let configured = ModelSelection::parse("openai/configured").unwrap();
        let override_model = ModelSelection::parse("codex/override").unwrap();
        assert_eq!(
            resolve_model(Some(override_model.clone()), Some(configured.clone())).unwrap(),
            override_model
        );
        assert_eq!(
            resolve_model(None, Some(configured.clone())).unwrap(),
            configured
        );
        assert!(matches!(
            resolve_model(None, None),
            Err(Error::ModelNotConfigured)
        ));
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
    fn session_history_matches_example() {
        let turns = [
            turn(
                "Draft a plan: implement XYZ",
                "Plan: modify parser, dispatcher, tests...",
            ),
            turn("Implement the plan", "Implemented parser support and..."),
            turn("Fix the failing test", "Fixed the fixture..."),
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
        let turns = vec![turn("hello", "world"); 10];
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
    fn full_history_preserves_multiline_bodies_and_long_unicode_text() {
        let prompt = format!(
            "  Review:\n\n```rust\n    {}\n```\n\n",
            "界e\u{301}".repeat(150)
        );
        let response = format!("\n  Answer  \n{}", "z".repeat(200));
        assert_eq!(
            format_full_session_history(&[turn(&prompt, &response)]),
            format!("1  User:\n{prompt}\n   Assistant:\n{response}\n")
        );
    }

    #[test]
    fn full_history_handles_empty_bodies_controls_and_multi_digit_ids() {
        assert_eq!(format_full_session_history(&[]), "");
        assert_eq!(
            format_full_session_history(&[turn("", "\x1b[31mred\x1b[0m\x07\r\n\ttext")]),
            "1  User:\n(empty)\n\n   Assistant:\nred\n    text\n"
        );
        assert_eq!(
            format_full_session_history(&[turn(" \n", "\x00")]),
            "1  User:\n \n\n   Assistant:\n(empty)\n"
        );
        let turns = vec![turn("hello", "world"); 10];
        assert!(format_full_session_history(&turns).ends_with(
            "9  User:\nhello\n\n   Assistant:\nworld\n\n10  User:\nhello\n\n    Assistant:\nworld\n"
        ));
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
