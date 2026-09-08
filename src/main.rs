use std::process::ExitCode;

use clap::Parser;
use lm::{app, cancellation::Cancellation, cli::Cli, config::ConfigPaths, ui};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse_from(lm::cli::normalize_args(std::env::args_os()));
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

    let (progress, events) = tokio::sync::mpsc::unbounded_channel();
    let cancellation = Cancellation::new();
    match ui::drive(
        app::execute(cli, &cwd, &paths, progress, cancellation.clone()),
        events,
        cancellation,
    )
    .await
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(lm::error::Error::Interrupted) => {
            eprintln!("lm: interrupted");
            ExitCode::from(130)
        }
        Err(error) => {
            eprintln!("lm: {error}");
            ExitCode::from(1)
        }
    }
}
