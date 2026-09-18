use std::ffi::OsString;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// A TCP port published on host loopback for one invocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PortMapping {
    pub host: u16,
    pub guest: u16,
}

impl std::str::FromStr for PortMapping {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (host, guest) = value.split_once(':').unwrap_or((value, value));
        let parse = |part: &str| {
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            part.parse::<u16>().ok().filter(|port| *port != 0)
        };
        match (parse(host), parse(guest)) {
            (Some(host), Some(guest)) => Ok(Self { host, guest }),
            _ => Err("expected HOST:GUEST or PORT, with ports in 1..=65535".into()),
        }
    }
}

/// A guest-loopback listener targeting a fixed host-loopback service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RemotePortMapping {
    pub guest: u16,
    pub host: u16,
}

impl std::str::FromStr for RemotePortMapping {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mapping = value
            .parse::<PortMapping>()
            .map_err(|_| "expected GUEST:HOST or PORT, with ports in 1..=65535".to_owned())?;
        Ok(Self {
            guest: mapping.host,
            host: mapping.guest,
        })
    }
}

pub(crate) fn validate_remote_ports(ports: &[RemotePortMapping]) -> Result<(), String> {
    let mut guests = std::collections::HashSet::new();
    for port in ports {
        if port.host == 0 || port.guest == 0 {
            return Err("ports must be in 1..=65535".into());
        }
        if !guests.insert(port.guest) {
            return Err(format!(
                "guest port {} is forwarded more than once",
                port.guest
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_ports(ports: &[PortMapping]) -> Result<(), String> {
    let mut hosts = std::collections::HashSet::new();
    for port in ports {
        if port.host == 0 || port.guest == 0 {
            return Err("ports must be in 1..=65535".into());
        }
        if !hosts.insert(port.host) {
            return Err(format!(
                "host port {} is published more than once",
                port.host
            ));
        }
    }
    Ok(())
}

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

    /// Publish a TCP port on 127.0.0.1 for this invocation (repeatable).
    /// A single number uses the same host and guest port.
    #[arg(
        short = 'L',
        long = "local-forward",
        value_name = "HOST:GUEST|PORT",
        requires = "prompt"
    )]
    pub ports: Vec<PortMapping>,

    /// Forward guest loopback TCP to host loopback (repeatable; requires guest socat).
    #[arg(
        short = 'R',
        long = "remote-forward",
        value_name = "GUEST:HOST|PORT",
        requires = "prompt"
    )]
    pub remote_ports: Vec<RemotePortMapping>,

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
    let mut option_value = false;
    let mut prompt_mode = false;
    for arg in args {
        if literal || option_value {
            option_value = false;
            normalized.push(arg);
            continue;
        }
        if arg == "--" || (!prompt_mode && (arg == "init" || arg == "config" || arg == "auth")) {
            literal = true;
        } else if arg == "--effort"
            || arg == "-e"
            || arg == "-L"
            || arg == "--local-forward"
            || arg == "-R"
            || arg == "--remote-forward"
        {
            option_value = true;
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
    fn port_spellings_shorthand_and_combinations() {
        for flag in ["--local-forward", "-L"] {
            for mode in ["--new", "--btw"] {
                let cli = parse(&[
                    "lm",
                    mode,
                    flag,
                    "8080:3000",
                    "-L",
                    "9000",
                    "-ro",
                    "-e",
                    "high",
                    "prompt",
                ])
                .unwrap();
                assert_eq!(
                    cli.ports,
                    vec![
                        super::PortMapping {
                            host: 8080,
                            guest: 3000
                        },
                        super::PortMapping {
                            host: 9000,
                            guest: 9000
                        }
                    ]
                );
                assert!(cli.readonly);
            }
            assert!(parse(&["lm", flag, "3000"]).is_err());
            assert!(parse(&["lm", "init", flag, "3000"]).is_err());
        }
        assert!(parse(&["lm", "prompt", "--local-forward=1234"]).is_ok());
        assert!(parse(&["lm", "-L1234", "prompt"]).is_ok());
        assert!(parse(&["lm", "--", "-L"]).unwrap().ports.is_empty());
    }

    #[test]
    fn remote_forward_syntax_and_listener_validation() {
        for flag in ["-R", "--remote-forward"] {
            let cli = parse(&[
                "lm",
                "-L",
                "8080:3000",
                flag,
                "8080:5432",
                "-R9000",
                "-ro",
                "prompt",
            ])
            .unwrap();
            assert_eq!(
                cli.remote_ports,
                vec![
                    super::RemotePortMapping {
                        guest: 8080,
                        host: 5432
                    },
                    super::RemotePortMapping {
                        guest: 9000,
                        host: 9000
                    },
                ]
            );
            super::validate_ports(&cli.ports).unwrap();
            super::validate_remote_ports(&cli.remote_ports).unwrap();
            assert!(cli.readonly);
            assert!(parse(&["lm", flag, "1234"]).is_err());
            assert!(parse(&["lm", "init", flag, "1234"]).is_err());
            for value in [
                "", "0", "65536", "-1", "+1", "1:0", "1:", ":1", "1:2:3", "a", " 1",
            ] {
                assert!(parse(&["lm", flag, value, "prompt"]).is_err());
            }
        }
        let cli = parse(&["lm", "-R1:2", "-R1:3", "prompt"]).unwrap();
        assert!(
            super::validate_remote_ports(&cli.remote_ports)
                .unwrap_err()
                .contains("guest port 1")
        );
        let cli = parse(&["lm", "-R1:2", "-R3:2", "prompt"]).unwrap();
        super::validate_remote_ports(&cli.remote_ports).unwrap();
        let cli = parse(&["lm", "-L1:2", "--local-forward=1:3", "prompt"]).unwrap();
        assert!(super::validate_ports(&cli.ports).is_err());
        assert!(parse(&["lm", "--", "-R"]).unwrap().remote_ports.is_empty());
        // Values must not be rewritten as the -ro alias.
        assert!(parse(&["lm", "-R", "-ro", "prompt"]).is_err());
    }

    #[test]
    fn invalid_ports_and_duplicate_hosts_are_rejected() {
        for value in [
            "", "0", "65536", "-1", "+1", "abc", "1:", ":1", "1:2:3", "1:0", "1:65536", " 1",
        ] {
            assert!(
                parse(&["lm", "--local-forward", value, "prompt"]).is_err(),
                "{value}"
            );
        }
        assert_eq!(
            "1:65535".parse::<super::PortMapping>().unwrap().guest,
            65535
        );
        for value in ["3000", "3000:9000"] {
            let cli = parse(&["lm", "-L", "3000", "-L", value, "prompt"]).unwrap();
            assert!(
                super::validate_ports(&cli.ports)
                    .unwrap_err()
                    .contains("3000")
            );
        }
        for flag in ["-L", "--local-forward"] {
            let args: Vec<_> = ["lm", flag, "-ro", "prompt"]
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect();
            assert_eq!(normalize_args(args.clone()), args);
        }
    }

    #[test]
    fn port_help_describes_syntax() {
        use clap::CommandFactory;
        let help = Cli::command().render_long_help().to_string();
        for text in [
            "--local-forward",
            "-L",
            "HOST:GUEST|PORT",
            "127.0.0.1",
            "repeatable",
        ] {
            assert!(help.contains(text));
        }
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
    fn parses_all_reasoning_option_values() {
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
