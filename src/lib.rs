mod app;
mod cli;
mod compose;

use std::{
    io::{self, Write as _},
    process::ExitCode,
};

use clap::Parser;
use cli::{Command, Shell, ShellOperation};
use lm_core::{Cancellation, Error, Result};
use lm_state::{config::ConfigPaths, context, templates};
use lm_terminal::{ScreenMode, drive};
use tokio::signal::unix::{SignalKind, signal};

/// Parse the process arguments and run one `lm` invocation.
pub async fn run() -> ExitCode {
    match dispatch(cli::Cli::parse()).await {
        Ok(code) => code,
        Err(Error::Interrupted) => {
            let _ = writeln!(io::stderr(), "lm: interrupted");
            ExitCode::from(130)
        }
        Err(error) => {
            let _ = writeln!(
                io::stderr(),
                "lm: {}",
                lm_terminal::sanitize(&error.to_string())
            );
            ExitCode::from(1)
        }
    }
}

async fn dispatch(cli: cli::Cli) -> Result<ExitCode> {
    if let Some(Command::Shell { operation }) = cli.command.as_ref() {
        return match operation {
            ShellOperation::Id => write_data(&format!("{}\n", uuid::Uuid::new_v4())),
            ShellOperation::Init { shell } => write_data(match shell {
                Shell::Bash => include_str!("../shell/lm.bash"),
                Shell::Fish => include_str!("../shell/lm.fish"),
                Shell::Nushell => include_str!("../shell/lm.nu"),
                Shell::Zsh => include_str!("../shell/lm.zsh"),
            }),
        }
        .map(|()| ExitCode::SUCCESS);
    }
    let cancellation = Cancellation::new();
    let mut listeners = tokio::task::JoinSet::new();
    let mut listen = |kind, name| -> Result<()> {
        let mut events =
            signal(kind).map_err(|e| Error::Message(format!("listen for {name}: {e}")))?;
        let token = cancellation.clone();
        listeners.spawn(async move {
            events.recv().await;
            token.cancel();
        });
        Ok(())
    };
    listen(SignalKind::interrupt(), "interrupt")?;
    // Allow terminal restoration and microVM cleanup. Other commands
    // retain their own SIGTERM handling.
    if matches!(
        cli.command,
        Some(Command::Switch { session_id: None } | Command::Exec { .. })
    ) {
        listen(SignalKind::terminate(), "termination")?;
    }
    execute(cli, cancellation).await
}

fn write_data(text: &str) -> Result<()> {
    io::stdout()
        .lock()
        .write_all(text.as_bytes())
        .map_err(|error| Error::Message(format!("write stdout: {error}")))
}

async fn execute(cli: cli::Cli, cancellation: Cancellation) -> Result<ExitCode> {
    let cwd = std::env::current_dir()
        .map_err(|e| Error::Message(format!("determine current directory: {e}")))?;
    let paths = ConfigPaths::from_env()?;
    if let Some(Command::Exec { sandbox, argv }) = cli.command {
        return match app::exec(sandbox, &argv, &cwd, &paths, &cancellation).await {
            // The interrupted command may have filled the stderr pipe.
            Err(Error::Interrupted) => Ok(ExitCode::from(130)),
            result => result.map(ExitCode::from),
        };
    }
    let mut options = cli.options;
    let mut edited_fork = None;
    let edit = cli.edit || cli.prompt.is_none();
    let mut input = cli.prompt.unwrap_or_default();
    let context = if let Some(Command::Fork {
        session,
        from,
        turn,
        edit: fork_edit,
    }) = cli.command
    {
        let context = context::discover(&cwd)?.ok_or(Error::NoContext)?;
        let Some((fork, draft)) =
            app::fork(&context, session, from, turn, fork_edit, &cancellation).await?
        else {
            return Ok(ExitCode::SUCCESS);
        };
        input = draft.prompt;
        options.new = true;
        options.attachments = draft.paths;
        edited_fork = Some((fork, draft.attachments));
        Some(context)
    } else if let Some(command) = cli.command {
        return drive(
            ScreenMode::Primary,
            cancellation,
            |events, cancellation| async move {
                app::execute_command(command, &cwd, &paths, &events, &cancellation).await
            },
        )
        .await
        .map(|()| ExitCode::SUCCESS);
    } else {
        context::discover(&cwd)?
    };
    let resolve =
        |name: &str, args: &[&str]| templates::resolve(&paths, context.as_ref(), name, args);
    let mut prompt = if cli.template {
        let args: Vec<_> = cli.template_args.iter().map(String::as_str).collect();
        let expanded = resolve(&input, &args)?.text;
        if !edit && expanded.trim().is_empty() && options.attachments.is_empty() {
            return Err(Error::Message(format!(
                "template {input:?} expanded to a blank prompt and no attachments were supplied"
            )));
        }
        expanded
    } else {
        input
    };
    if edit {
        app::preflight_composition(context.as_ref(), &options, &cancellation).await?;
        // Finish the edit before drive() takes terminal input or enters raw mode.
        prompt = compose::prompt(
            &mut options,
            &prompt,
            edited_fork.is_some(),
            app::workspace_root(context.as_ref(), &cwd),
            &cancellation,
            resolve,
        )
        .await?;
    }
    let mut invocation = app::Invocation::prepare(context, options, prompt, &paths)?;
    invocation.edited_fork = edited_fork;
    drive(
        ScreenMode::Alternate,
        cancellation,
        |events, cancellation| async move {
            invocation.execute(&cwd, &paths, events, cancellation).await
        },
    )
    .await
    .map(|()| ExitCode::SUCCESS)
}
