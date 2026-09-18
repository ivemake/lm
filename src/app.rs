use std::path::Path;

use tokio::sync::mpsc::UnboundedSender;

use crate::{
    agent::{self, AgentRequest},
    cancellation::Cancellation,
    cli::{
        AuthOperation, Cli, Command, ConfigOperation, PortMapping, ReasoningEffort,
        RemotePortMapping, validate_ports, validate_remote_ports,
    },
    config::{self, ConfigPaths},
    context::{self, Context},
    error::{Error, Result},
    event::ProgressEvent,
    history::StoredHistory,
    session::{self, SessionWriteGuard, Turn},
};

pub async fn execute(
    cli: Cli,
    cwd: &Path,
    paths: &ConfigPaths,
    progress: UnboundedSender<ProgressEvent>,
    cancellation: Cancellation,
) -> Result<String> {
    if let Some(command) = cli.command {
        if cli.new
            || cli.btw
            || cli.effort.is_some()
            || cli.readonly
            || !cli.ports.is_empty()
            || !cli.remote_ports.is_empty()
            || cli.prompt.is_some()
        {
            return Err(Error::Message(
                "--new, --btw, --effort, --readonly, -L, -R, and PROMPT cannot be used with a subcommand"
                    .into(),
            ));
        }
        return execute_command(command, cwd, paths, &progress, &cancellation).await;
    }

    validate_ports(&cli.ports).map_err(Error::Message)?;
    validate_remote_ports(&cli.remote_ports).map_err(Error::Message)?;
    let context = context::discover(cwd)?;
    match cli.prompt {
        None => {
            if cli.new
                || cli.btw
                || cli.effort.is_some()
                || cli.readonly
                || !cli.ports.is_empty()
                || !cli.remote_ports.is_empty()
            {
                return Err(Error::Message(
                    "--new, --btw, --effort, --readonly, -L, and -R require a prompt".into(),
                ));
            }
            status(context.as_ref(), paths, &cancellation).await
        }
        Some(prompt) => {
            run_prompt(PromptRequest {
                context: context.as_ref(),
                paths,
                cwd,
                prompt: &prompt,
                new: cli.new,
                btw: cli.btw,
                effort: cli.effort,
                readonly: cli.readonly,
                ports: &cli.ports,
                remote_ports: &cli.remote_ports,
                progress: &progress,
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
    progress: &UnboundedSender<ProgressEvent>,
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
                    let (path, mut stored) =
                        config::scope_config(paths, context.as_ref(), args.global)?;
                    config::set(&mut stored, &key, &value)?;
                    config::save(&path, &stored)?;
                    Ok(String::new())
                }
            }
        }
        Command::Auth(args) => match args.operation {
            AuthOperation::Login { provider } if provider == "codex" => {
                tokio::select! {
                    result = crate::oauth::login(progress) => result?,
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

async fn status(
    context: Option<&Context>,
    paths: &ConfigPaths,
    cancellation: &Cancellation,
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
                if let Some(last) = log.turns.last() {
                    output.push_str("Last message: ");
                    output.push_str(&indent_continuation(last.response.trim_end()));
                    output.push('\n');
                }
                Ok(output)
            }
        },
    }
}

fn indent_continuation(value: &str) -> String {
    value.replace('\n', "\n  ")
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
    history: StoredHistory,
}

struct PromptRequest<'a> {
    context: Option<&'a Context>,
    paths: &'a ConfigPaths,
    cwd: &'a Path,
    prompt: &'a str,
    new: bool,
    btw: bool,
    effort: Option<ReasoningEffort>,
    readonly: bool,
    ports: &'a [PortMapping],
    remote_ports: &'a [RemotePortMapping],
    progress: &'a UnboundedSender<ProgressEvent>,
    cancellation: Cancellation,
}

async fn run_prompt(request: PromptRequest<'_>) -> Result<String> {
    let PromptRequest {
        context,
        paths,
        cwd,
        prompt,
        new,
        btw,
        effort,
        readonly,
        ports,
        remote_ports,
        progress,
        cancellation,
    } = request;
    if (new || btw) && context.is_none() {
        return Err(Error::NoContext);
    }
    let effective = config::effective(paths, context)?;
    let selection = effective.model.ok_or(Error::ModelNotConfigured)?;
    let workspace_root = context.map_or(cwd, |context| context.root.as_path());
    let prepared = prepare_session(context, new, btw, &cancellation).await?;
    let started_at = session::now();

    let outcome = agent::run(AgentRequest {
        provider: selection.provider,
        model: &selection.model,
        workspace_root,
        cwd,
        sandbox: &effective.sandbox,
        effort,
        readonly,
        ports,
        remote_ports,
        history: prepared.history,
        prompt,
        progress: progress.clone(),
        cancellation,
    })
    .await?;

    if prepared.mode == SessionMode::Persist {
        prepared
            .guard
            .expect("persist mode owns an exclusive session guard")
            .append(Turn {
                started_at,
                completed_at: session::now(),
                provider: selection.provider,
                model: selection.model,
                prompt: prompt.to_owned(),
                response: outcome.output.clone(),
                messages: outcome.messages,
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
            history: StoredHistory::default(),
        });
    };
    if btw {
        let current = session::current(context)?.ok_or(Error::NoCurrentSession)?;
        let guard = current.lock_shared(cancellation).await?;
        let stored = history(&guard.load()?.turns);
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
    let stored = history(&guard.load()?.turns);
    Ok(PreparedSession {
        mode: SessionMode::Persist,
        guard: Some(guard),
        history: stored,
    })
}

fn history(turns: &[Turn]) -> StoredHistory {
    let mut history = StoredHistory::default();
    for turn in turns {
        history.extend(&turn.messages);
    }
    history
}
