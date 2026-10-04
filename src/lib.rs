mod agent;
mod app;
mod cancellation;
mod cli;
mod config;
mod context;
mod error;
mod event;
mod history;
mod oauth;
mod progress;
mod retry;
mod sandbox;
mod sandbox_forward;
#[cfg(test)]
mod sandbox_host;
mod sandbox_network;
mod session;
mod tools;
mod ui;
mod ui_driver;
mod ui_layout;
mod ui_markdown;
mod ui_text;

use std::process::ExitCode;

use clap::Parser;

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
    let paths = match config::ConfigPaths::from_env() {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("lm: {error}");
            return ExitCode::from(1);
        }
    };

    match ui::drive(|events, cancellation| app::execute(cli, &cwd, &paths, events, cancellation))
        .await
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(error::Error::Interrupted) => {
            eprintln!("lm: interrupted");
            ExitCode::from(130)
        }
        Err(error) => {
            eprintln!("lm: {error}");
            ExitCode::from(1)
        }
    }
}
