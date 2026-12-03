mod app;
mod cli;
mod compose;

use std::process::ExitCode;

use clap::Parser;
use lm_core::{Cancellation, Error, Result};
use lm_state::{config::ConfigPaths, context, templates};
use lm_terminal::{ScreenMode, drive};
use tokio::signal::unix::{SignalKind, signal};

/// Parse the process arguments and run one `lm` invocation.
pub async fn run() -> ExitCode {
    match dispatch(cli::Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(Error::Interrupted) => {
            eprintln!("lm: interrupted");
            ExitCode::from(130)
        }
        Err(error) => {
            eprintln!("lm: {}", lm_terminal::sanitize(&error.to_string()));
            ExitCode::from(1)
        }
    }
}

async fn dispatch(cli: cli::Cli) -> Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())
        .map_err(|e| Error::Message(format!("listen for interrupt: {e}")))?;
    let cancellation = Cancellation::new();
    let token = cancellation.clone();
    let listener = tokio::spawn(async move {
        interrupt.recv().await;
        token.cancel();
    });
    let result = execute(cli, cancellation).await;
    listener.abort();
    result
}

async fn execute(cli: cli::Cli, cancellation: Cancellation) -> Result<()> {
    let cwd = std::env::current_dir()
        .map_err(|e| Error::Message(format!("determine current directory: {e}")))?;
    let paths = ConfigPaths::from_env()?;
    if let Some(command) = cli.command {
        return drive(
            ScreenMode::Primary,
            cancellation,
            |events, cancellation| async move {
                app::execute_command(command, &cwd, &paths, &events, &cancellation).await
            },
        )
        .await;
    }

    let context = context::discover(&cwd)?;
    let resolve =
        |name: &str, args: &[&str]| templates::resolve(&paths, context.as_ref(), name, args);
    let edit = cli.edit || cli.prompt.is_none();
    let input = cli.prompt.unwrap_or_default();
    let mut options = cli.options;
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
        // Finish the edit before drive() takes terminal input or enters raw mode.
        prompt = compose::prompt(
            &mut options,
            &prompt,
            app::workspace_root(context.as_ref(), &cwd),
            &cancellation,
            resolve,
        )
        .await?;
    }
    lm_core::validate_ports(&options.ports).map_err(Error::Message)?;
    lm_core::validate_remote_ports(&options.remote_ports).map_err(Error::Message)?;
    let invocation = app::Invocation {
        context,
        options,
        prompt,
    };
    drive(
        ScreenMode::Alternate,
        cancellation,
        |events, cancellation| invocation.execute(&cwd, &paths, events, cancellation),
    )
    .await
}
