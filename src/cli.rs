use clap::{
    Args, Parser, Subcommand,
    builder::{PossibleValuesParser, TypedValueParser},
};
use lm_core::{BindMountSpec, ReasoningEffort};
use lm_state::config::{ModelSelection, NetworkMode};

pub use lm_core::{PortMapping, RemotePortMapping};
#[cfg(test)]
use lm_core::{validate_ports, validate_remote_ports};

#[derive(Debug, Parser)]
#[command(
    name = "lm",
    version,
    about = "A minimal Unix-native AI agent harness",
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    #[command(flatten)]
    pub options: PromptOptions,

    /// Compose in $EDITOR before running (automatic when PROMPT is omitted).
    #[arg(short = 'i', long)]
    pub edit: bool,

    #[command(subcommand)]
    pub command: Option<Command>,

    /// Interpret PROMPT as a named template and expand it with ARGs.
    #[arg(short = 't', long = "template", requires = "prompt")]
    pub template: bool,

    /// Literal prompt (quote prompts containing spaces), or template name with -t.
    #[arg(value_name = "PROMPT")]
    pub prompt: Option<String>,

    /// Positional arguments for the selected template.
    #[arg(value_name = "ARG", requires = "template")]
    pub template_args: Vec<String>,
}

#[derive(Debug, Args, Default)]
pub struct PromptOptions {
    /// Start a new session before sending the prompt.
    #[arg(long, conflicts_with = "btw")]
    pub new: bool,

    /// Record a separate session without selecting it.
    #[arg(long, conflicts_with_all = ["btw", "new", "session"])]
    pub detached: bool,

    /// Use a saved session without changing the shell selection.
    #[arg(long, value_name = "UUID", value_parser = parse_session_id, conflicts_with = "new")]
    pub session: Option<uuid::Uuid>,

    /// Use current session history without logging this invocation.
    #[arg(long, conflicts_with = "new")]
    pub btw: bool,

    /// Use a provider-qualified model for this prompt instead of the configured model.
    #[arg(
        short = 'm',
        long,
        value_name = "PROVIDER/MODEL",
        value_parser = parse_model
    )]
    pub model: Option<ModelSelection>,

    /// Set the model's reasoning effort for this prompt.
    #[arg(short = 'e', long, value_parser = effort_parser())]
    pub effort: Option<ReasoningEffort>,

    /// Attach a file to the prompt through the model API (repeatable).
    #[arg(short = 'a', long = "attach", value_name = "PATH")]
    pub attachments: Vec<std::path::PathBuf>,

    #[command(flatten)]
    pub sandbox: SandboxOptions,
}

#[derive(Debug, Args, Default)]
pub struct SandboxOptions {
    /// Grant a configured secret for this invocation (repeatable).
    #[arg(long = "secret", value_name = "NAME")]
    pub secrets: Vec<String>,
    /// Override outbound sandbox networking for this invocation.
    #[arg(long, value_parser = network_parser())]
    pub network: Option<NetworkMode>,

    /// Allow writes to the guest workspace for this invocation (read-only by default).
    #[arg(short = 'w', long = "write")]
    pub allow_writes: bool,

    /// Bind a host directory or file for this invocation (repeatable; defaults to ro).
    /// Only directories can be mounted rw.
    #[arg(short = 'v', long = "mount", value_name = "HOST:GUEST[:ro|rw]")]
    pub mounts: Vec<BindMountSpec>,

    /// Publish a TCP port on 127.0.0.1 for this invocation (repeatable).
    /// A single number uses the same host and guest port.
    #[arg(short = 'L', long = "local-forward", value_name = "HOST:GUEST|PORT")]
    pub ports: Vec<PortMapping>,

    /// Forward guest loopback TCP to host loopback (repeatable; requires guest socat).
    #[arg(short = 'R', long = "remote-forward", value_name = "GUEST:HOST|PORT")]
    pub remote_ports: Vec<RemotePortMapping>,
}

#[derive(Debug, Subcommand)]
pub enum SecretOperation {
    /// List secret names, environment variables, and allowed hosts.
    List,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Inspect available sandbox secrets.
    #[command(subcommand)]
    Secret(SecretOperation),
    /// Run a command in the configured microVM without starting an agent.
    Exec {
        #[command(flatten)]
        sandbox: SandboxOptions,
        /// Guest executable and arguments, passed directly without a shell.
        #[arg(last = true, required = true, value_name = "COMMAND")]
        argv: Vec<String>,
    },
    /// Initialize a context in the current directory, preserving existing files.
    Init,
    /// Print the current session metadata and saved chat history.
    History {
        /// Inspect a saved session without changing the shell selection.
        #[arg(long, value_name = "UUID", value_parser = parse_session_id)]
        session: Option<uuid::Uuid>,
        /// Show complete prompts, responses, and interruption or failure status.
        #[arg(short, long)]
        full: bool,
    },
    /// Copy an inclusive range of turns and select the new session in integrated shells.
    ///
    /// Turns start at 1. Negative numbers count back from the latest turn
    /// (-1 is the penultimate turn). Plain forks print the new UUID.
    /// For example, lm fork 4 --from 2 --edit copies turns 2 and 3,
    /// then opens prompt 4 in $EDITOR and submits it on save.
    Fork {
        /// Fork a saved session instead of the current shell selection.
        #[arg(long, value_name = "UUID", value_parser = parse_session_id)]
        session: Option<uuid::Uuid>,
        /// Last turn to include (defaults to the latest).
        #[arg(allow_negative_numbers = true)]
        turn: Option<isize>,
        /// First turn to include (defaults to 1).
        #[arg(long, value_name = "TURN", allow_negative_numbers = true)]
        from: Option<isize>,
        /// Edit the final prompt in $EDITOR and run it in place of that turn.
        #[arg(long)]
        edit: bool,
    },
    /// Show a saved invocation.
    Show {
        /// Inspect a saved session without changing the shell selection.
        #[arg(long, value_name = "UUID", value_parser = parse_session_id)]
        session: Option<uuid::Uuid>,
        /// One-based invocation number from history (defaults to the latest).
        #[arg(value_name = "TURN")]
        turn: Option<std::num::NonZeroUsize>,
        /// Show intermediate messages and tool activity.
        #[arg(long)]
        events: bool,
    },
    /// List the skills available to a prompt in this workspace.
    Skills,
    /// List the prompt templates available from the current directory.
    Templates,
    /// List saved sessions, most recently updated first.
    Sessions {
        /// Show every saved session.
        #[arg(long, conflicts_with = "limit")]
        all: bool,
        /// Maximum number of sessions to show (default: 20).
        #[arg(long, value_name = "N")]
        limit: Option<std::num::NonZeroUsize>,
    },
    /// Select an existing session in the calling shell (requires shell integration).
    Switch {
        /// Full session UUID from `lm sessions`. Omit to search interactively.
        #[arg(value_name = "SESSION_ID", value_parser = parse_session_id)]
        session_id: Option<uuid::Uuid>,
    },
    /// Generate shell integration code or an identity.
    Shell {
        #[command(subcommand)]
        operation: ShellOperation,
    },
    /// Read or update configuration.
    Config(ConfigArgs),
    /// Manage provider authentication.
    Auth(AuthArgs),
}

#[derive(Debug, Subcommand)]
pub enum ShellOperation {
    /// Generate a random shell identity.
    Id,
    /// Print the integration script for a supported shell.
    Init {
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[derive(Clone, Debug, clap::ValueEnum)]
pub enum Shell {
    Bash,
    Fish,
    Nushell,
    Zsh,
}

fn network_parser() -> impl TypedValueParser<Value = NetworkMode> {
    PossibleValuesParser::new(NetworkMode::ALL.map(NetworkMode::as_str))
        .map(|value| NetworkMode::parse(&value).expect("validated network mode"))
}

fn effort_parser() -> impl TypedValueParser<Value = ReasoningEffort> {
    PossibleValuesParser::new(ReasoningEffort::ALL.map(ReasoningEffort::as_str))
        .map(|value| value.parse().expect("validated effort name"))
}

fn parse_model(value: &str) -> Result<ModelSelection, String> {
    ModelSelection::parse(value).map_err(|error| error.to_string())
}

fn parse_session_id(value: &str) -> Result<uuid::Uuid, &'static str> {
    lm_state::session::parse_id(value)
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
    /// Set a value (project model goes to config.local.toml; sandbox to config.toml).
    /// `sandbox.dns_nameservers` and `models.<provider>/<model>.max_input_tokens` require --global.
    Set { key: String, value: String },
    /// Print an effective value, or only the global value with --global.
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

    use super::{Cli, NetworkMode, ReasoningEffort};

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    #[test]
    fn exec_separates_sandbox_flags_from_guest_arguments() {
        let cli = parse(&[
            "lm",
            "exec",
            "-R",
            "5432",
            "-L8080",
            "-w",
            "--network",
            "none",
            "-v",
            "./data:/data",
            "--",
            "cargo",
            "test",
            "--test",
            "integration",
            "--",
            "a b",
            "",
            "$x",
        ])
        .unwrap();
        let Some(super::Command::Exec { sandbox, argv }) = cli.command else {
            panic!()
        };
        assert_eq!(
            argv,
            [
                "cargo",
                "test",
                "--test",
                "integration",
                "--",
                "a b",
                "",
                "$x"
            ]
        );
        assert_eq!(sandbox.remote_ports, ["5432".parse().unwrap()]);
        assert_eq!(sandbox.ports, ["8080".parse().unwrap()]);
        assert!(sandbox.allow_writes);
        assert_eq!(sandbox.network, Some(NetworkMode::None));
        assert_eq!(sandbox.mounts.len(), 1);
        assert!(parse(&["lm", "exec", "--"]).is_err());
        assert!(parse(&["lm", "exec", "echo"]).is_err());
        assert!(parse(&["lm", "exec", "--new", "--", "echo"]).is_err());
        assert_eq!(
            parse(&["lm", "--", "exec"]).unwrap().prompt.as_deref(),
            Some("exec")
        );
    }

    #[test]
    fn template_invocations_share_prompt_flags_but_not_literal_parsing() {
        let cli = parse(&["lm", "--btw", "--template", "history"]).unwrap();
        assert!(cli.template && cli.command.is_none() && cli.template_args.is_empty());
        assert_eq!(cli.prompt.as_deref(), Some("history"));
        let cli = parse(&["lm", "-t", "review", "API stability", "-w", "--", "-x"]).unwrap();
        assert!(cli.template && cli.options.sandbox.allow_writes);
        assert_eq!(cli.template_args, ["API stability", "-x"]);
        for args in [
            vec!["lm", "-t"],
            vec!["lm", "-p", "review"],
            vec!["lm", "--prompt-template", "review"],
            vec!["lm", "review", "stability"],
            vec!["lm", "history", "-t", "review"],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
        let literal = parse(&["lm", "--", "-t"]).unwrap();
        assert!(!literal.template);
        assert_eq!(literal.prompt.as_deref(), Some("-t"));
    }

    #[test]
    fn only_prompt_invocations_are_execution() {
        for args in [
            vec!["lm"],
            vec!["lm", "hello"],
            vec!["lm", "--new", "hello"],
            vec!["lm", "--", "history"],
        ] {
            assert!(parse(&args).unwrap().command.is_none(), "{args:?}");
        }

        let id = "550e8400-e29b-41d4-a716-446655440000";
        for args in [
            vec!["lm", "init"],
            vec!["lm", "history"],
            vec!["lm", "show"],
            vec!["lm", "sessions"],
            vec!["lm", "switch", id],
            vec!["lm", "config", "get", "model"],
            vec!["lm", "auth", "login", "codex"],
        ] {
            assert!(parse(&args).unwrap().command.is_some(), "{args:?}");
        }
    }

    #[test]
    fn skills_command_takes_no_arguments_and_preserves_literal_prompt() {
        let cli = parse(&["lm", "skills"]).unwrap();
        assert!(matches!(cli.command, Some(super::Command::Skills)));
        assert!(cli.command.is_some());
        for arg in ["extra", "--new", "--all", "-w"] {
            assert!(parse(&["lm", "skills", arg]).is_err());
        }
        let cli = parse(&["lm", "--", "skills"]).unwrap();
        assert_eq!(cli.prompt.as_deref(), Some("skills"));
        assert!(cli.command.is_none());
    }

    #[test]
    fn templates_command_is_distinct_from_template_and_literal_prompts() {
        let cli = parse(&["lm", "templates"]).unwrap();
        assert!(matches!(cli.command, Some(super::Command::Templates)));
        assert!(cli.command.is_some());
        for arg in [
            "extra", "--new", "--btw", "-w", "-t", "--all", "--model", "--attach",
        ] {
            assert!(parse(&["lm", "templates", arg]).is_err(), "{arg}");
        }
        for (flag, template) in [("--", false), ("-t", true)] {
            let cli = parse(&["lm", flag, "templates"]).unwrap();
            assert!(cli.command.is_none());
            assert_eq!(cli.template, template);
            assert_eq!(cli.prompt.as_deref(), Some("templates"));
        }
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
            Some(super::Command::Switch { session_id: Some(session_id) }) if session_id == uuid::Uuid::parse_str(id).unwrap()));
        assert!(matches!(
            parse(&["lm", "switch"]).unwrap().command,
            Some(super::Command::Switch { session_id: None })
        ));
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
    fn new_flag_and_constraints() {
        let cli = parse(&["lm", "--new", "hello"]).unwrap();
        assert!(cli.options.new);
        assert_eq!(cli.prompt.as_deref(), Some("hello"));
        assert!(parse(&["lm", "--new"]).is_ok());
        let id = "550e8400-e29b-41d4-a716-446655440000";
        assert!(parse(&["lm", "--btw", "--session", id, "hello"]).is_ok());
        assert!(parse(&["lm", "--session", "bad", "hello"]).is_err());
        for flag in ["--new", "--detached"] {
            assert!(parse(&["lm", flag, "--session", id, "hello"]).is_err());
            assert!(parse(&["lm", flag, "--btw", "hello"]).is_err());
        }
        assert!(parse(&["lm", "--detached", "--new", "hello"]).is_err());
        assert!(parse(&["lm", "show", "--new"]).is_err());
        assert!(parse(&["lm", "history", "--new"]).is_err());
        assert!(parse(&["lm", "--new", "hello", "show"]).is_err());

        let error = parse(&["lm", "-n", "hello"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnknownArgument);

        let cli = parse(&["lm", "--", "-n"]).unwrap();
        assert!(!cli.options.new);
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
                Some(super::Command::Show { turn, events: false, .. }) if turn.map(std::num::NonZeroUsize::get) == expected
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
                Some(super::Command::History { full, .. }) if full == expected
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
                    cli.options.sandbox.ports,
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
                assert!(cli.options.sandbox.allow_writes);
            }
            assert!(parse(&["lm", flag, "3000"]).is_ok());
            assert!(parse(&["lm", "init", flag, "3000"]).is_err());
        }
        assert!(parse(&["lm", "prompt", "--local-forward=1234"]).is_ok());
        assert!(parse(&["lm", "-L1234", "prompt"]).is_ok());
        assert!(
            parse(&["lm", "--", "-L"])
                .unwrap()
                .options
                .sandbox
                .ports
                .is_empty()
        );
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
                cli.options.sandbox.remote_ports,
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
            super::validate_ports(&cli.options.sandbox.ports).unwrap();
            super::validate_remote_ports(&cli.options.sandbox.remote_ports).unwrap();
            assert!(cli.options.sandbox.allow_writes);
            assert!(parse(&["lm", flag, "1234"]).is_ok());
            assert!(parse(&["lm", "init", flag, "1234"]).is_err());
            for value in [
                "", "0", "65536", "-1", "+1", "1:0", "1:", ":1", "1:2:3", "a", " 1",
            ] {
                assert!(parse(&["lm", flag, value, "prompt"]).is_err());
            }
        }
        let cli = parse(&["lm", "-R1:2", "-R1:3", "prompt"]).unwrap();
        assert!(
            super::validate_remote_ports(&cli.options.sandbox.remote_ports)
                .unwrap_err()
                .contains("guest port 1")
        );
        let cli = parse(&["lm", "-R1:2", "-R3:2", "prompt"]).unwrap();
        super::validate_remote_ports(&cli.options.sandbox.remote_ports).unwrap();
        let cli = parse(&["lm", "-L1:2", "--local-forward=1:3", "prompt"]).unwrap();
        assert!(super::validate_ports(&cli.options.sandbox.ports).is_err());
        assert!(
            parse(&["lm", "--", "-R"])
                .unwrap()
                .options
                .sandbox
                .remote_ports
                .is_empty()
        );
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
                super::validate_ports(&cli.options.sandbox.ports)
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
            assert!(!parse(&args).unwrap().options.sandbox.allow_writes);
        }
        for flag in ["--write", "-w"] {
            assert!(
                parse(&["lm", flag, "prompt"])
                    .unwrap()
                    .options
                    .sandbox
                    .allow_writes
            );
            assert!(
                parse(&["lm", "prompt", flag])
                    .unwrap()
                    .options
                    .sandbox
                    .allow_writes
            );
            let cli = parse(&["lm", "--new", "init", flag]).unwrap();
            assert!(cli.options.sandbox.allow_writes);
            assert_eq!(cli.prompt.as_deref(), Some("init"));
            for mode in ["--new", "--btw"] {
                let cli = parse(&["lm", mode, flag, "-e", "high", "prompt"]).unwrap();
                assert!(cli.options.sandbox.allow_writes);
                assert_eq!(cli.options.effort, Some(ReasoningEffort::High));
            }
            assert!(parse(&["lm", flag]).is_ok());
            assert!(parse(&["lm", flag, "prompt", "init"]).is_err());
            assert!(parse(&["lm", "init", flag]).is_err());
        }
    }

    #[test]
    fn write_preserves_literals_and_rejects_invalid_values() {
        for flag in ["-w", "--write"] {
            let cli = parse(&["lm", "--", flag]).unwrap();
            assert!(!cli.options.sandbox.allow_writes);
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
    fn attachments_are_repeatable_for_direct_or_composed_prompts() {
        for flag in ["--attach", "-a"] {
            let cli = parse(&["lm", flag, "one.pdf", "--attach=two.png", "prompt"]).unwrap();
            assert_eq!(
                cli.options.attachments,
                vec![
                    std::path::PathBuf::from("one.pdf"),
                    std::path::PathBuf::from("two.png")
                ]
            );
            assert!(parse(&["lm", flag, "one.pdf"]).is_ok());
            assert!(parse(&["lm", "history", flag, "one.pdf"]).is_err());
        }
        let cli = parse(&["lm", "--", "--attach"]).unwrap();
        assert!(cli.options.attachments.is_empty());
        assert_eq!(cli.prompt.as_deref(), Some("--attach"));
    }

    #[test]
    fn model_override_spellings_validation_and_constraints() {
        for flag in ["--model", "-m"] {
            let cli = parse(&["lm", flag, "openai/gpt-5.2", "prompt"]).unwrap();
            let model = cli.options.model.unwrap();
            assert_eq!(model.parts(), ("openai", "gpt-5.2"));

            assert!(parse(&["lm", flag, "openai/org/model", "prompt"]).is_ok());
            assert!(parse(&["lm", flag, "openai/gpt-5.2"]).is_ok());
            assert!(parse(&["lm", "history", flag, "openai/gpt-5.2"]).is_err());
        }
        assert!(parse(&["lm", "prompt", "--model=codex/gpt-5.3-codex"]).is_ok());
        assert!(parse(&["lm", "--model", "anthropic/claude", "prompt"]).is_ok());
        for value in ["gpt-5.2", "/gpt-5.2", "openai/"] {
            assert!(parse(&["lm", "--model", value, "prompt"]).is_err());
        }

        let cli = parse(&["lm", "--", "--model"]).unwrap();
        assert!(cli.options.model.is_none());
        assert_eq!(cli.prompt.as_deref(), Some("--model"));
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
            assert_eq!(cli.options.effort, Some(expected));
        }

        let cli = Cli::try_parse_from(["lm", "-e", "low", "prompt"]).unwrap();
        assert_eq!(cli.options.effort, Some(ReasoningEffort::Low));
    }

    #[test]
    fn help_lists_supported_reasoning_efforts() {
        let help = Cli::try_parse_from(["lm", "--help"]).unwrap_err();
        assert_eq!(help.kind(), ErrorKind::DisplayHelp);
        assert!(
            help.to_string()
                .contains("[possible values: none, minimal, low, medium, high, xhigh]")
        );
    }

    #[test]
    fn network_accepts_only_supported_modes_for_prompts() {
        for mode in NetworkMode::ALL {
            let cli = Cli::try_parse_from(["lm", "--network", mode.as_str(), "prompt"]).unwrap();
            assert_eq!(cli.options.sandbox.network, Some(mode));
        }
        assert!(Cli::try_parse_from(["lm", "--network", "all"]).is_err());
        assert!(Cli::try_parse_from(["lm", "init", "--network", "none"]).is_err());
        let help = Cli::try_parse_from(["lm", "--help"])
            .unwrap_err()
            .to_string();
        assert!(help.contains("--network"));
        assert!(help.contains("allowlist, public, none"));
    }

    #[test]
    fn rejects_invalid_reasoning_effort() {
        let error = Cli::try_parse_from(["lm", "--effort", "extreme", "prompt"])
            .expect_err("invalid effort should be rejected");
        assert_eq!(error.kind(), ErrorKind::InvalidValue);
    }

    #[test]
    fn compose_examples_and_subcommand_conflicts() {
        let cli = parse(&["lm", "-w", "-e", "high"]).unwrap();
        assert!(cli.prompt.is_none() && cli.options.sandbox.allow_writes);
        assert_eq!(cli.options.effort, Some(ReasoningEffort::High));
        assert!(parse(&["lm", "-i", "implement the plan"]).unwrap().edit);
        let template = parse(&["lm", "--edit", "-t", "implement"]).unwrap();
        assert!(template.edit && template.template);
        assert!(parse(&["lm", "history", "--edit"]).is_err());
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
