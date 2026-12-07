use std::time::Duration;

use rig::schemars::JsonSchema;
use serde::Deserialize;

use lm_core::{BashReport, BashStatus, EventSink, ProgressEvent};

use crate::sandbox::{CommandError, SandboxTurn};

const DEFAULT_TIMEOUT_SECONDS: u64 = 120;
const MAX_TIMEOUT_SECONDS: u64 = 3_600;

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[schemars(crate = "rig::schemars", deny_unknown_fields)]
pub struct BashArgs {
    pub command: String,
    #[serde(default = "default_timeout")]
    #[schemars(range(min = 1, max = MAX_TIMEOUT_SECONDS))]
    pub timeout_seconds: u64,
}

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_SECONDS
}

pub async fn run(
    sandbox: &SandboxTurn,
    args: BashArgs,
    events: Option<&EventSink>,
) -> std::result::Result<String, String> {
    if args.command.trim().is_empty() {
        return Err("command cannot be empty".into());
    }
    if args.timeout_seconds == 0 || args.timeout_seconds > MAX_TIMEOUT_SECONDS {
        return Err(format!(
            "timeout_seconds must be between 1 and {MAX_TIMEOUT_SECONDS}"
        ));
    }

    let output = sandbox
        .run_bash_shell(
            &args.command,
            Duration::from_secs(args.timeout_seconds),
            events,
        )
        .await;
    let (report, text) = match output {
        Ok(output) => (
            BashReport {
                status: if output.code < 0 {
                    BashStatus::Signaled
                } else {
                    BashStatus::Exited(output.code)
                },
                stdout: output.stdout,
                stderr: output.stderr,
                stdout_truncated: output.stdout_truncated,
                stderr_truncated: output.stderr_truncated,
            },
            output.model_output.expect("bash collects model output"),
        ),
        Err(CommandError::Timeout) => (
            BashReport {
                status: BashStatus::TimedOut {
                    seconds: args.timeout_seconds,
                },
                stdout: Vec::new(),
                stderr: Vec::new(),
                stdout_truncated: false,
                stderr_truncated: false,
            },
            "[discarded after timeout]".into(),
        ),
        Err(CommandError::Message(message)) => return Err(message),
    };
    let status = match report.status {
        BashStatus::Exited(code) => code.to_string(),
        BashStatus::Signaled => "terminated by signal".into(),
        BashStatus::TimedOut { seconds } => format!("timed out after {seconds}s"),
    };
    let result = format!("status: {status}\noutput:\n{text}");
    let succeeded = matches!(report.status, BashStatus::Exited(0));
    if let Some(events) = events {
        events.emit(ProgressEvent::BashFinished(report));
    }
    if succeeded { Ok(result) } else { Err(result) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lm_core::BashStream;

    #[tokio::test]
    async fn background_descendants_cannot_bypass_timeout() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(temp.path(), true);
        let started = std::time::Instant::now();
        let output = run(
            &sandbox,
            BashArgs {
                command: "sleep 30 & echo started".into(),
                timeout_seconds: 1,
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(output.contains("timed out after 1s"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn streams_output_before_the_command_finishes() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(temp.path(), true);
        let (progress, mut events) = tokio::sync::mpsc::unbounded_channel();
        let progress = EventSink::new(progress);
        let task = tokio::spawn(async move {
            run(
                &sandbox,
                BashArgs {
                    command: "printf first; sleep 1; printf second".into(),
                    timeout_seconds: 5,
                },
                Some(&progress),
            )
            .await
        });

        let event = tokio::time::timeout(Duration::from_millis(500), events.recv())
            .await
            .expect("first output should arrive before the sleep ends")
            .expect("progress channel should remain open");
        assert!(matches!(
            event,
            ProgressEvent::BashOutput {
                stream: BashStream::Stdout,
                bytes
            } if bytes == b"first"
        ));
        assert!(!task.is_finished());
        let result = task.await.unwrap().unwrap();
        assert!(result.contains("firstsecond"));
    }

    #[tokio::test]
    async fn captures_status_and_both_streams() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let sandbox = SandboxTurn::for_test_with_allow_writes(temp.path(), true);
        let output = run(
            &sandbox,
            BashArgs {
                command: "echo out; echo err >&2; exit 7".into(),
                timeout_seconds: 5,
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(output.contains("status: 7"));
        assert!(output.starts_with("status: 7\noutput:\n"));
        assert!(output.contains("out\n"));
        assert!(output.contains("err\n"));
    }
}
