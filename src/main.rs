use std::process::ExitCode;

use clap::Parser;
use lm::{app, cli::Cli, config::ConfigPaths};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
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

    match app::execute(cli, &cwd, &paths).await {
        Ok(output) => {
            print!("{output}");
            ExitCode::SUCCESS
        }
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
