use std::time::Duration;

use rig::schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    event::{BashReport, BashStatus, ProgressEvent},
    sandbox::{CommandError, SandboxTurn},
};

const MAX_OUTPUT_BYTES: usize = 50 * 1024;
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
    progress: Option<&UnboundedSender<ProgressEvent>>,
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
        .run_shell(
            &args.command,
            Duration::from_secs(args.timeout_seconds),
            MAX_OUTPUT_BYTES,
            progress,
        )
        .await;
    let report = match output {
        Ok(output) => BashReport {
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
        Err(CommandError::Timeout) => BashReport {
            status: BashStatus::TimedOut {
                seconds: args.timeout_seconds,
            },
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
        },
        Err(CommandError::Message(message)) => return Err(message),
    };
    if let Some(progress) = progress {
        let _ = progress.send(ProgressEvent::BashFinished(report.clone()));
    }
    format_report(&report)
}

fn format_report(report: &BashReport) -> std::result::Result<String, String> {
    let succeeded = matches!(report.status, BashStatus::Exited(0));
    let mut result = match report.status {
        BashStatus::Exited(code) => format!("status: {code}\n"),
        BashStatus::Signaled => "status: terminated by signal\n".to_owned(),
        BashStatus::TimedOut { seconds } => format!("status: timed out after {seconds}s\n"),
    };
    result.push_str("stdout:\n");
    if matches!(report.status, BashStatus::TimedOut { .. }) {
        result.push_str("[discarded after timeout]");
    } else {
        result.push_str(&String::from_utf8_lossy(&report.stdout));
    }
    if report.stdout_truncated {
        result.push_str("\n[stdout truncated]");
    }
    if !result.ends_with('\n') {
        result.push('\n');
    }
    result.push_str("stderr:\n");
    if matches!(report.status, BashStatus::TimedOut { .. }) {
        result.push_str("[discarded after timeout]");
    } else {
        result.push_str(&String::from_utf8_lossy(&report.stderr));
    }
    if report.stderr_truncated {
        result.push_str("\n[stderr truncated]");
    }
    if succeeded { Ok(result) } else { Err(result) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::BashStream;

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
        assert!(output.contains("stdout:\nout"));
        assert!(output.contains("stderr:\nerr"));
    }
}
