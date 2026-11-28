mod app;
mod cli;

use std::process::ExitCode;

use clap::Parser;
use lm_core::Error;
use lm_state::config::ConfigPaths;

/// Parse the process arguments and run one `lm` invocation.
pub async fn run() -> ExitCode {
    let cli = cli::Cli::parse();
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            eprintln!("lm: determine current directory: {error}");
            return ExitCode::from(1);
        }
    };
    let paths = match ConfigPaths::from_env() {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("lm: {error}");
            return ExitCode::from(1);
        }
    };

    let screen_mode = if cli.executes_prompt() {
        lm_terminal::ScreenMode::Alternate
    } else {
        lm_terminal::ScreenMode::Primary
    };
    match lm_terminal::drive(screen_mode, |events, cancellation| {
        app::execute(cli, &cwd, &paths, events, cancellation)
    })
    .await
    {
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
