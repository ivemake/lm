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
    #[arg(short = 'n', long, conflicts_with = "btw", requires = "prompt")]
    pub new: bool,

    /// Use current session history without appending this turn.
    #[arg(long, conflicts_with = "new", requires = "prompt")]
    pub btw: bool,

    /// Set the model's reasoning effort for this prompt.
    #[arg(short = 'e', long, value_enum, requires = "prompt")]
    pub effort: Option<ReasoningEffort>,

    /// Allow writes to the guest workspace for this prompt (read-only by default).
    #[arg(short = 'w', long = "write", requires = "prompt")]
    pub allow_writes: bool,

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

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Initialize an lm context in the current directory.
    Init,
    /// Print the current session metadata and saved chat history.
    History {
        /// Show complete user prompts and final assistant responses without truncation.
        #[arg(short, long)]
        full: bool,
    },
    /// Print a complete saved user prompt and final assistant response.
    Show {
        /// One-based turn ID from history (defaults to the latest completed turn).
        #[arg(value_name = "TURN")]
        turn: Option<std::num::NonZeroUsize>,
    },
    /// List saved sessions, most recently updated first.
    Sessions {
        /// Show every saved session.
        #[arg(long, conflicts_with = "limit")]
        all: bool,
        /// Maximum number of sessions to show (default: 20).
        #[arg(long, value_name = "N")]
        limit: Option<std::num::NonZeroUsize>,
    },
    /// Select an existing session for subsequent invocations.
    Switch {
        /// Full session UUID from `lm sessions`.
        #[arg(value_name = "SESSION_ID", value_parser = parse_session_id)]
        session_id: String,
    },
    /// Read or update configuration.
    Config(ConfigArgs),
    /// Manage provider authentication.
    Auth(AuthArgs),
}

fn parse_session_id(value: &str) -> Result<String, String> {
    let id = uuid::Uuid::parse_str(value).map_err(|_| "expected a full session UUID".to_owned())?;
    if value.len() != 36 {
        return Err("expected a full hyphenated session UUID".into());
    }
    Ok(id.to_string())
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

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    #[test]
    fn session_commands_preserve_explicit_limits_and_literal_prompts() {
        assert!(matches!(
            parse(&["lm", "sessions"]).unwrap().command,
            Some(super::Command::Sessions {
                all: false,
                limit: None
            })
        ));
        assert!(
            matches!(parse(&["lm", "sessions", "--limit", "20"]).unwrap().command,
            Some(super::Command::Sessions { all: false, limit: Some(n) }) if n.get() == 20)
        );
        assert!(matches!(
            parse(&["lm", "sessions", "--all"]).unwrap().command,
            Some(super::Command::Sessions {
                all: true,
                limit: None
            })
        ));
        let id = "550e8400-e29b-41d4-a716-446655440000";
        assert!(matches!(parse(&["lm", "switch", id]).unwrap().command,
            Some(super::Command::Switch { session_id }) if session_id == id));
        for name in ["sessions", "switch"] {
            let cli = parse(&["lm", "--", name]).unwrap();
            assert_eq!(cli.prompt.as_deref(), Some(name));
            assert!(cli.command.is_none());
        }
        for flag in ["--new", "--btw", "-w", "--full", "-e", "-L", "-R"] {
            assert!(parse(&["lm", "sessions", flag]).is_err());
            assert!(parse(&["lm", "switch", id, flag]).is_err());
        }
    }

    #[test]
    fn new_flag_spellings_and_constraints() {
        for flag in ["--new", "-n"] {
            let cli = parse(&["lm", flag, "hello"]).unwrap();
            assert!(cli.new);
            assert_eq!(cli.prompt.as_deref(), Some("hello"));
            assert!(parse(&["lm", flag]).is_err());
            assert!(parse(&["lm", flag, "--btw", "hello"]).is_err());
            assert!(parse(&["lm", "show", flag]).is_err());
            assert!(parse(&["lm", "history", flag]).is_err());
            assert!(parse(&["lm", flag, "hello", "show"]).is_err());
        }
        let cli = parse(&["lm", "--", "-n"]).unwrap();
        assert!(!cli.new);
        assert_eq!(cli.prompt.as_deref(), Some("-n"));
    }

    #[test]
    fn show_command_accepts_optional_positive_turn() {
        for (args, expected) in [
            (vec!["lm", "show"], None),
            (vec!["lm", "show", "1"], Some(1)),
            (vec!["lm", "show", "10"], Some(10)),
        ] {
            assert!(matches!(
                parse(&args).unwrap().command,
                Some(super::Command::Show { turn }) if turn.map(std::num::NonZeroUsize::get) == expected
            ));
        }
        for args in [
            vec!["lm", "show", "0"],
            vec!["lm", "show", "-1"],
            vec!["lm", "show", "abc"],
            vec!["lm", "show", "999999999999999999999999999999"],
            vec!["lm", "show", "1", "2"],
            vec!["lm", "show", "--new"],
            vec!["lm", "show", "--btw"],
            vec!["lm", "show", "-w"],
            vec!["lm", "show", "-e", "high"],
            vec!["lm", "show", "-L", "8080"],
            vec!["lm", "show", "-R", "8080"],
            vec!["lm", "show", "--full"],
            vec!["lm", "--new", "prompt", "show"],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
        let cli = parse(&["lm", "--", "show"]).unwrap();
        assert_eq!(cli.prompt.as_deref(), Some("show"));
        assert!(cli.command.is_none());
    }

    #[test]
    fn history_command_and_full_flags() {
        for (args, expected) in [
            (vec!["lm", "history"], false),
            (vec!["lm", "history", "-f"], true),
            (vec!["lm", "history", "--full"], true),
        ] {
            assert!(matches!(
                parse(&args).unwrap().command,
                Some(super::Command::History { full }) if full == expected
            ));
        }
        for args in [
            vec!["lm", "-f"],
            vec!["lm", "--full", "prompt"],
            vec!["lm", "init", "--full"],
            vec!["lm", "history", "prompt"],
            vec!["lm", "history", "--new"],
            vec!["lm", "history", "--btw"],
            vec!["lm", "history", "-w"],
            vec!["lm", "history", "-e", "high"],
            vec!["lm", "history", "-L", "8080"],
            vec!["lm", "history", "-R", "8080"],
            vec!["lm", "--new", "prompt", "history"],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
        let cli = parse(&["lm", "--", "history"]).unwrap();
        assert_eq!(cli.prompt.as_deref(), Some("history"));
        assert!(cli.command.is_none());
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
                    "-w",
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
                assert!(cli.allow_writes);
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
                "-w",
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
            assert!(cli.allow_writes);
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
        assert!(parse(&["lm", "-R", "-w", "prompt"]).is_err());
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
            assert!(parse(&["lm", flag, "-w", "prompt"]).is_err());
        }
    }

    #[test]
    fn write_spellings_and_combinations() {
        for args in [
            vec!["lm", "prompt"],
            vec!["lm", "--new", "prompt"],
            vec!["lm", "--btw", "prompt"],
            vec!["lm", "-e", "high", "-L3000", "-R5432", "prompt"],
        ] {
            assert!(!parse(&args).unwrap().allow_writes);
        }
        for flag in ["--write", "-w"] {
            assert!(parse(&["lm", flag, "prompt"]).unwrap().allow_writes);
            assert!(parse(&["lm", "prompt", flag]).unwrap().allow_writes);
            let cli = parse(&["lm", "--new", "init", flag]).unwrap();
            assert!(cli.allow_writes);
            assert_eq!(cli.prompt.as_deref(), Some("init"));
            for mode in ["--new", "--btw"] {
                let cli = parse(&["lm", mode, flag, "-e", "high", "prompt"]).unwrap();
                assert!(cli.allow_writes);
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
    fn write_preserves_literals_and_rejects_invalid_values() {
        for flag in ["-w", "--write"] {
            let cli = parse(&["lm", "--", flag]).unwrap();
            assert!(!cli.allow_writes);
            assert_eq!(cli.prompt.as_deref(), Some(flag));
        }
        for args in [
            vec!["lm", "-e", "-w", "prompt"],
            vec!["lm", "--effort", "-w", "prompt"],
            vec!["lm", "--effort=-w", "prompt"],
            vec!["lm", "-e-w", "prompt"],
            vec!["lm", "config", "set", "model", "-w"],
            vec!["lm", "--write=false", "prompt"],
        ] {
            assert!(parse(&args).is_err());
        }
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
