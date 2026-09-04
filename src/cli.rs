use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
}

impl ReasoningEffort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "lm",
    version,
    about = "A minimal Unix-native AI agent harness",
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    /// Start a new session before sending the prompt.
    #[arg(long, conflicts_with = "btw", requires = "prompt")]
    pub new: bool,

    /// Use current session history without appending this turn.
    #[arg(long, conflicts_with = "new", requires = "prompt")]
    pub btw: bool,

    /// Set the model's reasoning effort for this prompt.
    #[arg(short = 'e', long, value_enum, requires = "prompt")]
    pub effort: Option<ReasoningEffort>,

    #[command(subcommand)]
    pub command: Option<Command>,

    /// Prompt to send. Quote prompts containing spaces.
    #[arg(value_name = "PROMPT")]
    pub prompt: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Initialize an lm context in the current directory.
    Init,
    /// Read or update configuration.
    Config(ConfigArgs),
    /// Manage provider authentication.
    Auth(AuthArgs),
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    /// Operate on the user-wide configuration instead of this context.
    #[arg(long)]
    pub global: bool,

    #[command(subcommand)]
    pub operation: ConfigOperation,
}

#[derive(Debug, Subcommand)]
pub enum ConfigOperation {
    /// Set a configuration value.
    Set { key: String, value: String },
    /// Print a configuration value.
    Get { key: String },
}

#[derive(Debug, Args)]
pub struct AuthArgs {
    #[command(subcommand)]
    pub operation: AuthOperation,
}

#[derive(Debug, Subcommand)]
pub enum AuthOperation {
    /// Authenticate with a provider.
    Login {
        /// Provider to authenticate with (currently: codex).
        provider: String,
    },
}

#[cfg(test)]
mod tests {
    use clap::{Parser, error::ErrorKind};

    use super::{Cli, ReasoningEffort};

    #[test]
    fn parses_all_reasoning_effort_values() {
        for (value, expected) in [
            ("none", ReasoningEffort::None),
            ("minimal", ReasoningEffort::Minimal),
            ("low", ReasoningEffort::Low),
            ("medium", ReasoningEffort::Medium),
            ("high", ReasoningEffort::High),
            ("xhigh", ReasoningEffort::Xhigh),
        ] {
            let cli = Cli::try_parse_from(["lm", "--effort", value, "prompt"]).unwrap();
            assert_eq!(cli.effort, Some(expected));
        }

        let cli = Cli::try_parse_from(["lm", "-e", "low", "prompt"]).unwrap();
        assert_eq!(cli.effort, Some(ReasoningEffort::Low));
    }

    #[test]
    fn rejects_invalid_reasoning_effort() {
        let error = Cli::try_parse_from(["lm", "--effort", "extreme", "prompt"])
            .expect_err("invalid effort should be rejected");
        assert_eq!(error.kind(), ErrorKind::InvalidValue);
    }

    #[test]
    fn reasoning_effort_requires_a_prompt() {
        let error = Cli::try_parse_from(["lm", "--effort", "high"])
            .expect_err("effort without a prompt should be rejected");
        assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn reasoning_effort_conflicts_with_subcommands() {
        let error = Cli::try_parse_from(["lm", "--effort", "high", "prompt", "init"])
            .expect_err("effort with a subcommand should be rejected");
        assert!(matches!(
            error.kind(),
            ErrorKind::ArgumentConflict | ErrorKind::MissingRequiredArgument
        ));
    }
}
