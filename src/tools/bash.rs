use std::time::Duration;

use serde::Deserialize;
use tokio::sync::mpsc::UnboundedSender;

#[cfg(test)]
use crate::event::BashStream;
use crate::{
    event::ProgressEvent,
    sandbox::{CommandError, CommandOutput, SandboxTurn},
};

const MAX_OUTPUT_BYTES: usize = 50 * 1024;
const DEFAULT_TIMEOUT_SECONDS: u64 = 120;
const MAX_TIMEOUT_SECONDS: u64 = 3_600;

#[derive(Clone, Debug, Deserialize)]
pub struct BashArgs {
    pub command: String,
    #[serde(default = "default_timeout")]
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
    match output {
        Ok(output) => format_output(output),
        Err(CommandError::Timeout) => Err(format!(
            "status: timed out after {}s\nstdout:\n[discarded after timeout]\nstderr:\n[discarded after timeout]",
            args.timeout_seconds
        )),
        Err(CommandError::Message(message)) => Err(message),
    }
}

fn format_output(output: CommandOutput) -> std::result::Result<String, String> {
    let succeeded = output.code == 0;
    let mut result = String::new();
    if output.code < 0 {
        result.push_str("status: terminated by signal\n");
    } else {
        result.push_str(&format!("status: {}\n", output.code));
    }

    result.push_str("stdout:\n");
    result.push_str(&String::from_utf8_lossy(&output.stdout));
    if output.stdout_truncated {
        result.push_str("\n[stdout truncated]");
    }
    if !result.ends_with('\n') {
        result.push('\n');
    }
    result.push_str("stderr:\n");
    result.push_str(&String::from_utf8_lossy(&output.stderr));
    if output.stderr_truncated {
        result.push_str("\n[stderr truncated]");
    }
    if succeeded { Ok(result) } else { Err(result) }
}

#[cfg(test)]
pub(crate) async fn run_host_for_test(
    cwd: &std::path::Path,
    command_text: &str,
    timeout: Duration,
    max_output_bytes: usize,
    progress: Option<&UnboundedSender<ProgressEvent>>,
) -> std::result::Result<CommandOutput, CommandError> {
    use std::process::Stdio;
    use tokio::io::{AsyncRead, AsyncReadExt};

    async fn drain<R>(
        mut reader: R,
        limit: usize,
        stream: BashStream,
        progress: Option<&UnboundedSender<ProgressEvent>>,
    ) -> std::io::Result<(Vec<u8>, bool)>
    where
        R: AsyncRead + Unpin,
    {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 8 * 1024];
        let mut truncated = false;
        loop {
            let count = reader.read(&mut buffer).await?;
            if count == 0 {
                break;
            }
            let remaining = limit.saturating_sub(bytes.len());
            let keep = remaining.min(count);
            bytes.extend_from_slice(&buffer[..keep]);
            if keep > 0
                && let Some(progress) = progress
            {
                let _ = progress.send(ProgressEvent::BashOutput {
                    stream,
                    bytes: buffer[..keep].to_vec(),
                });
            }
            truncated |= keep < count;
        }
        Ok((bytes, truncated))
    }

    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .arg("-lc")
        .arg(command_text)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|error| CommandError::Message(format!("start shell: {error}")))?;
    let pid = child.id();
    let mut guard = ProcessGroupGuard(pid);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| CommandError::Message("failed to capture shell stdout".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| CommandError::Message("failed to capture shell stderr".into()))?;
    let completed = tokio::time::timeout(timeout, async {
        let (status, stdout, stderr) = tokio::join!(
            child.wait(),
            drain(stdout, max_output_bytes, BashStream::Stdout, progress),
            drain(stderr, max_output_bytes, BashStream::Stderr, progress)
        );
        (status, stdout, stderr)
    })
    .await;
    match completed {
        Ok((status, stdout, stderr)) => {
            guard.0 = None;
            let status = status
                .map_err(|error| CommandError::Message(format!("wait for shell: {error}")))?;
            let (stdout, stdout_truncated) =
                stdout.map_err(|error| CommandError::Message(format!("read stdout: {error}")))?;
            let (stderr, stderr_truncated) =
                stderr.map_err(|error| CommandError::Message(format!("read stderr: {error}")))?;
            #[cfg(unix)]
            let code = {
                use std::os::unix::process::ExitStatusExt;
                status
                    .code()
                    .or_else(|| status.signal().map(|signal| -signal))
                    .unwrap_or(-1)
            };
            #[cfg(not(unix))]
            let code = status.code().unwrap_or(-1);
            Ok(CommandOutput {
                code,
                stdout,
                stderr,
                stdout_truncated,
                stderr_truncated,
            })
        }
        Err(_) => {
            drop(guard);
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(CommandError::Timeout)
        }
    }
}

#[cfg(test)]
struct ProcessGroupGuard(Option<u32>);

#[cfg(test)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0 {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn background_descendants_cannot_bypass_timeout() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let sandbox = SandboxTurn::for_test(temp.path());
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
        let sandbox = SandboxTurn::for_test(temp.path());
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
        let sandbox = SandboxTurn::for_test(temp.path());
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
