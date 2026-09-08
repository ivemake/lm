use std::ffi::OsString;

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

    /// Mount the guest workspace read-only for this prompt (alias: -ro).
    #[arg(long, requires = "prompt")]
    pub readonly: bool,

    #[command(subcommand)]
    pub command: Option<Command>,

    /// Prompt to send. Quote prompts containing spaces.
    #[arg(value_name = "PROMPT")]
    pub prompt: Option<String>,
}

/// Clap only supports single-character short flags. Normalize our exact `-ro`
/// spelling without interpreting option values, subcommand arguments, or the
/// literal prompt after `--`. Keep OS strings intact (including non-UTF-8 args).
pub fn normalize_args(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut args = args.into_iter();
    let mut normalized = Vec::new();
    if let Some(program) = args.next() {
        normalized.push(program);
    }
    let mut literal = false;
    let mut effort_value = false;
    let mut prompt_mode = false;
    for arg in args {
        if literal || effort_value {
            effort_value = false;
            normalized.push(arg);
            continue;
        }
        if arg == "--" || (!prompt_mode && (arg == "init" || arg == "config" || arg == "auth")) {
            literal = true;
        } else if arg == "--effort" || arg == "-e" {
            effort_value = true;
        } else if arg == "-ro" {
            prompt_mode = true;
            normalized.push(OsString::from("--readonly"));
            continue;
        }
        // args_conflicts_with_subcommands makes subsequent subcommand names
        // ordinary prompt text once a top-level argument has been supplied.
        prompt_mode = true;
        normalized.push(arg);
    }
    normalized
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

    use super::{Cli, ReasoningEffort, normalize_args};

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(normalize_args(args.iter().map(std::ffi::OsString::from)))
    }

    #[test]
    fn readonly_spellings_and_combinations() {
        assert!(!parse(&["lm", "prompt"]).unwrap().readonly);
        for flag in ["--readonly", "-ro"] {
            assert!(parse(&["lm", flag, "prompt"]).unwrap().readonly);
            assert!(parse(&["lm", "prompt", flag]).unwrap().readonly);
            let cli = parse(&["lm", "--new", "init", flag]).unwrap();
            assert!(cli.readonly);
            assert_eq!(cli.prompt.as_deref(), Some("init"));
            for mode in ["--new", "--btw"] {
                let cli = parse(&["lm", mode, flag, "-e", "high", "prompt"]).unwrap();
                assert!(cli.readonly);
                assert_eq!(cli.effort, Some(ReasoningEffort::High));
            }
            assert_eq!(
                parse(&["lm", flag]).unwrap_err().kind(),
                ErrorKind::MissingRequiredArgument
            );
            assert!(parse(&["lm", flag, "prompt", "init"]).is_err());
            assert!(parse(&["lm", "init", flag]).is_err());
        }
    }

    #[test]
    fn readonly_normalization_preserves_literals_and_values() {
        let cli = parse(&["lm", "--", "-ro"]).unwrap();
        assert!(!cli.readonly);
        assert_eq!(cli.prompt.as_deref(), Some("-ro"));
        for args in [
            vec!["lm", "-e", "-ro", "prompt"],
            vec!["lm", "--effort", "-ro", "prompt"],
            vec!["lm", "--effort=-ro", "prompt"],
            vec!["lm", "-e-ro", "prompt"],
            vec!["lm", "config", "set", "model", "-ro"],
            vec!["-ro", "--", "-ro"],
        ] {
            let original: Vec<std::ffi::OsString> =
                args.iter().map(std::ffi::OsString::from).collect();
            assert_eq!(normalize_args(original.clone()), original);
        }
        assert!(parse(&["lm", "-readonly", "prompt"]).is_err());
    }

    #[test]
    fn readonly_help_mentions_both_spellings() {
        use clap::CommandFactory;
        let help = Cli::command().render_long_help().to_string();
        assert!(help.contains("--readonly"));
        assert!(help.contains("-ro"));
    }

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
