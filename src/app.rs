use std::path::Path;

use tokio::sync::mpsc::UnboundedSender;

use crate::{
    agent,
    cli::{AuthOperation, Cli, Command, ConfigOperation, ReasoningEffort},
    config::{self, ConfigPaths},
    context::{self, Context},
    error::{Error, Result},
    event::ProgressEvent,
    session::{self, Turn},
};

pub async fn execute(
    cli: Cli,
    cwd: &Path,
    paths: &ConfigPaths,
    progress: UnboundedSender<ProgressEvent>,
) -> Result<String> {
    if let Some(command) = cli.command {
        if cli.new || cli.btw || cli.effort.is_some() || cli.prompt.is_some() {
            return Err(Error::Message(
                "--new, --btw, --effort, and PROMPT cannot be used with a subcommand".into(),
            ));
        }
        return execute_command(command, cwd, paths, &progress).await;
    }

    let context = context::discover(cwd)?;
    match cli.prompt {
        None => {
            if cli.new || cli.btw || cli.effort.is_some() {
                return Err(Error::Message(
                    "--new, --btw, and --effort require a prompt".into(),
                ));
            }
            status(context.as_ref(), paths)
        }
        Some(prompt) => {
            run_prompt(
                context.as_ref(),
                paths,
                cwd,
                &prompt,
                cli.new,
                cli.btw,
                cli.effort,
                &progress,
            )
            .await
        }
    }
}

async fn execute_command(
    command: Command,
    cwd: &Path,
    paths: &ConfigPaths,
    progress: &UnboundedSender<ProgressEvent>,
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
                crate::oauth::login(progress).await?;
                Ok("Codex login saved.\n".into())
            }
            AuthOperation::Login { provider } => Err(Error::Message(format!(
                "provider {provider:?} does not support OAuth login; expected `codex`"
            ))),
        },
    }
}

fn status(context: Option<&Context>, paths: &ConfigPaths) -> Result<String> {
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
                let guard = current.lock_shared()?;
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

async fn run_prompt(
    context: Option<&Context>,
    paths: &ConfigPaths,
    cwd: &Path,
    prompt: &str,
    new: bool,
    btw: bool,
    effort: Option<ReasoningEffort>,
    progress: &UnboundedSender<ProgressEvent>,
) -> Result<String> {
    if (new || btw) && context.is_none() {
        return Err(Error::NoContext);
    }
    let effective = config::effective(paths, context)?;
    let selection = effective.model.ok_or(Error::ModelNotConfigured)?;
    let provider = selection.provider;
    let model = selection.model;
    let sandbox = effective.sandbox;
    let workspace_root = context.map_or(cwd, |context| context.root.as_path());

    if context.is_none() {
        let outcome = agent::run(
            provider,
            &model,
            workspace_root,
            cwd,
            &sandbox,
            effort,
            Vec::new(),
            prompt,
            progress.clone(),
        )
        .await?;
        return Ok(outcome.output);
    }
    let context = context.expect("checked above");

    if btw {
        let current = session::current(context)?.ok_or(Error::NoCurrentSession)?;
        let guard = current.lock_shared()?;
        let log = guard.load()?;
        let history = history(&log.turns);
        let outcome = agent::run(
            provider,
            &model,
            workspace_root,
            cwd,
            &sandbox,
            effort,
            history,
            prompt,
            progress.clone(),
        )
        .await?;
        return Ok(outcome.output);
    }

    let current = if new {
        session::create_current(context)?
    } else {
        session::current_or_create(context)?
    };
    let guard = current.lock_exclusive()?;
    let log = guard.load()?;
    let history = history(&log.turns);
    let started_at = session::now();
    let outcome = agent::run(
        provider,
        &model,
        workspace_root,
        cwd,
        &sandbox,
        effort,
        history,
        prompt,
        progress.clone(),
    )
    .await?;
    let turn = Turn {
        started_at,
        completed_at: session::now(),
        provider,
        model,
        prompt: prompt.to_owned(),
        response: outcome.output.clone(),
        messages: outcome.messages,
    };
    guard.append(turn)?;
    Ok(outcome.output)
}

fn history(turns: &[Turn]) -> Vec<serde_json::Value> {
    turns
        .iter()
        .flat_map(|turn| turn.messages.iter().cloned())
        .collect()
}
