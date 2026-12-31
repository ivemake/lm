use std::time::Duration;

use rig::{
    schemars::JsonSchema,
    tool::{Tool, ToolContext, ToolExecutionError, ToolOutput},
};
use rig_agent::tool::ToolSet;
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
        Err(CommandError::Timeout(tail)) => (
            BashReport {
                status: BashStatus::TimedOut {
                    seconds: args.timeout_seconds,
                },
                stdout: Vec::new(),
                stderr: Vec::new(),
                stdout_truncated: false,
                stderr_truncated: false,
            },
            tail,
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

#[derive(Clone)]
struct BashTool {
    sandbox: SandboxTurn,
    events: EventSink,
}

impl Tool for BashTool {
    const NAME: &'static str = "bash";
    type Error = ToolExecutionError;
    type Args = BashArgs;
    type Output = ToolOutput;

    fn description(&self) -> String {
        "Inspect and modify files or run commands with /bin/sh -c in the sandbox invocation directory. Each call starts a fresh shell. The model receives a combined stdout/stderr tail in receive order, capped at 2,000 lines and 50 KiB. A truncation notice points to the full log when saved; the log is accessible only during this prompt. The foreground command is killed on timeout. For background jobs, use `nohup CMD </dev/null >LOG 2>&1 & echo $!`. Read LOG later, use the PID to monitor or stop the process, and save the exit code to a file if needed. Background jobs last at most until the sandbox shuts down.".into()
    }

    fn parameters(&self) -> serde_json::Value {
        rig::schemars::schema_for!(Self::Args).into()
    }

    async fn call(
        &self,
        _: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        run(&self.sandbox, args, Some(&self.events))
            .await
            .map(ToolOutput::text)
            .map_err(ToolExecutionError::other)
    }
}

pub fn default_tools(sandbox: SandboxTurn, events: EventSink) -> ToolSet {
    let mut tools = ToolSet::default();
    tools.add_tool(BashTool { sandbox, events });
    tools
}

#[cfg(test)]
pub(crate) async fn test_bash(sandbox: &SandboxTurn, command: &str) -> String {
    let result = run(
        sandbox,
        BashArgs {
            command: command.into(),
            timeout_seconds: 10,
        },
        None,
    )
    .await
    .unwrap();
    result
        .strip_prefix("status: 0\noutput:\n")
        .unwrap()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use lm_core::BashStream;

    #[test]
    fn registry_exposes_only_bash_with_its_argument_contract() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        let tools = default_tools(SandboxTurn::for_test(temp.path()), EventSink::new(progress));
        let definitions = tools.tool_definitions();
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].name, "bash");
        let schema = &definitions[0].parameters;
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["required"], json!(["command"]));
        let properties = schema["properties"].as_object().unwrap();
        assert_eq!(properties.len(), 2);
        assert_eq!(properties["command"]["type"], "string");
        let timeout = &properties["timeout_seconds"];
        assert_eq!(timeout["type"], "integer");
        assert_eq!(timeout["default"], 120);
        assert_eq!(timeout["minimum"].as_f64(), Some(1.0));
        assert_eq!(timeout["maximum"].as_f64(), Some(3600.0));
        let bash: BashArgs = serde_json::from_value(json!({"command": "true"})).unwrap();
        assert_eq!(bash.timeout_seconds, 120);

        assert!(serde_json::from_value::<BashArgs>(json!({})).is_err());
    }

    #[tokio::test]
    async fn tool_errors_keep_actionable_model_feedback() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        let tools = default_tools(SandboxTurn::for_test(temp.path()), EventSink::new(progress));
        let mut context = ToolContext::default();
        let result = tools
            .execute("bash", json!({"command":""}).to_string(), &mut context)
            .await;
        assert!(result.is_error());
        let feedback = result.output().as_text().unwrap();
        assert!(feedback.contains("command cannot be empty"), "{feedback}");
        assert_eq!(feedback, result.error().unwrap().message());
        let invalid = tools.execute("bash", "{}", &mut context).await;
        assert!(invalid.is_error());
        assert!(invalid.output().as_text().unwrap().contains("command"));
    }

    #[tokio::test]
    async fn registered_bash_preserves_execution_and_progress() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let (progress, mut events) = tokio::sync::mpsc::unbounded_channel();
        let tools = default_tools(
            SandboxTurn::for_test_with_allow_writes(temp.path(), true),
            EventSink::new(progress),
        );
        let mut context = ToolContext::default();
        let result = tools
            .execute(
                "bash",
                json!({"command": "printf hello > note && cat note"}).to_string(),
                &mut context,
            )
            .await;
        assert!(result.is_success());
        let output = result.output().as_text().unwrap();
        assert!(output.contains("status: 0"));
        assert!(output.contains("hello"));
        let mut finished = false;
        while let Ok(event) = events.try_recv() {
            finished |= matches!(event, ProgressEvent::BashFinished(_));
        }
        assert!(finished);
    }

    struct HostJob {
        temp: tempfile::TempDir,
        sandbox: SandboxTurn,
    }

    impl HostJob {
        async fn launch(script: &str) -> (Self, u32) {
            let temp = tempfile::tempdir_in("/tmp").unwrap();
            let sandbox = SandboxTurn::for_test_with_allow_writes(temp.path(), true);
            let job = Self { temp, sandbox };
            // The host backend gives each launcher its own process group.
            // Record it before spawning so cleanup also covers a malformed response.
            let command = format!(
                r#"echo $$ > group || exit 1
                   nohup sh -c '{script}' </dev/null >output.log 2>&1 & echo $!"#
            );
            let output = test_bash(&job.sandbox, &command).await;
            let pid = output.trim().parse::<u32>().unwrap();
            assert!(pid > 1);
            (job, pid)
        }
    }

    impl Drop for HostJob {
        fn drop(&mut self) {
            use rustix::process::{Pid, Signal, kill_process_group};

            if let Ok(group) = std::fs::read_to_string(self.temp.path().join("group"))
                && let Ok(id) = group.trim().parse::<i32>()
                && id > 1
                && let Some(pid) = Pid::from_raw(id)
            {
                let _ = kill_process_group(pid, Signal::KILL);
            }
        }
    }

    #[tokio::test]
    async fn redirected_background_command_returns_before_completion() {
        let (job, pid) = HostJob::launch("exec sleep 60").await;
        test_bash(&job.sandbox, &format!("kill -0 {pid}")).await;
    }

    #[tokio::test]
    async fn background_output_is_not_captured_by_launcher() {
        let (job, _) = HostJob::launch("echo stdout; echo stderr >&2; touch done").await;
        let output = test_bash(
            &job.sandbox,
            "until [ -f done ]; do sleep 0.1; done; cat output.log",
        )
        .await;
        assert_eq!(output, "stdout\nstderr\n");
    }

    #[tokio::test]
    async fn background_exit_status_is_readable_from_later_call() {
        let (job, _) =
            HostJob::launch(r#"(exit 17); echo "$?" > status.tmp && mv status.tmp status"#).await;
        let status = test_bash(
            &job.sandbox,
            "until [ -f status ]; do sleep 0.1; done; cat status",
        )
        .await;
        assert_eq!(status, "17\n");
    }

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
        assert_eq!(output, "status: timed out after 1s\noutput:\nstarted\n");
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
