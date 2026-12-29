use std::time::Duration;

use microsandbox::ExecEvent;

use lm_core::{BashStream, EventSink, ProgressEvent};

use super::{
    CLEANUP_TIMEOUT, CommandError, CommandOutput, Runtime, SandboxTurn, bash_logs::BashCapture,
    bash_tail::MAX_BYTES, guest_path,
};

impl SandboxTurn {
    pub(crate) async fn run_bash_shell(
        &self,
        command: &str,
        timeout: Duration,
        events: Option<&EventSink>,
    ) -> Result<CommandOutput, CommandError> {
        let mut capture = CommandCapture::new(MAX_BYTES, events);
        capture.bash = Some(BashCapture::new(
            self.inner.bash_logs.as_ref().map_err(String::as_str),
            &self.inner.runtime,
        ));
        self.run_shell_captured(command, timeout, capture).await
    }

    #[cfg(test)]
    pub(crate) async fn run_shell(
        &self,
        command: &str,
        timeout: Duration,
        max_output_bytes: usize,
        events: Option<&EventSink>,
    ) -> Result<CommandOutput, CommandError> {
        self.run_shell_captured(
            command,
            timeout,
            CommandCapture::new(max_output_bytes, events),
        )
        .await
    }

    async fn run_shell_captured(
        &self,
        command: &str,
        timeout: Duration,
        mut capture: CommandCapture<'_>,
    ) -> Result<CommandOutput, CommandError> {
        let code = match &self.inner.runtime {
            Runtime::Microsandbox(sandbox) => {
                let cwd = guest_path(&self.inner.cwd).map_err(CommandError::Message)?;
                let mut handle = sandbox
                    .shell_stream_with(command, |exec| exec.cwd(cwd).stdin_null())
                    .await
                    .map_err(|error| CommandError::Message(format!("start shell: {error}")))?;
                let control = handle.control();
                *self.inner.active_exec.lock().await = Some(control.clone());
                let result =
                    tokio::time::timeout(timeout, collect(&mut handle, &mut capture)).await;
                if result.is_err() {
                    let _ = control.kill().await;
                    let _ = tokio::time::timeout(CLEANUP_TIMEOUT, handle.wait()).await;
                }
                *self.inner.active_exec.lock().await = None;
                result.ok().transpose()
            }
            #[cfg(test)]
            Runtime::Host => {
                crate::sandbox_host::run_shell(&self.inner.cwd, command, timeout, &mut capture)
                    .await
            }
        };
        match code {
            Ok(Some(code)) => Ok(capture.finish(code).await),
            Ok(None) => {
                let tail = match capture.bash {
                    Some(bash) => bash.finish_timeout().await,
                    None => String::new(),
                };
                Err(CommandError::Timeout(tail))
            }
            Err(error) => {
                if let Some(bash) = &mut capture.bash {
                    bash.discard().await;
                }
                Err(error)
            }
        }
    }

    pub async fn cancel_active(&self) {
        let control = self.inner.active_exec.lock().await.clone();
        if let Some(control) = control {
            let _ = control.kill().await;
        }
    }
}

async fn collect(
    handle: &mut microsandbox::ExecHandle,
    capture: &mut CommandCapture<'_>,
) -> Result<i32, CommandError> {
    while let Some(event) = handle.recv().await {
        match event {
            ExecEvent::Started { .. } => {}
            ExecEvent::Stdout(bytes) => capture.push(BashStream::Stdout, &bytes).await,
            ExecEvent::Stderr(bytes) => capture.push(BashStream::Stderr, &bytes).await,
            ExecEvent::Exited { code } => return Ok(code),
            ExecEvent::Failed(error) => {
                return Err(CommandError::Message(format!(
                    "start shell in guest: {error:?}"
                )));
            }
            // Stdin errors are explicitly non-terminal in the SDK. This
            // execution uses null stdin, so keep draining until the exit event.
            ExecEvent::StdinError(_) => {}
        }
    }
    Err(CommandError::Message(
        "shell stream ended without an exit status".into(),
    ))
}

pub(crate) struct CommandCapture<'a> {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated: bool,
    stderr_truncated: bool,
    preview_limit: usize,
    events: Option<&'a EventSink>,
    bash: Option<BashCapture<'a>>,
}

impl<'a> CommandCapture<'a> {
    fn new(preview_limit: usize, events: Option<&'a EventSink>) -> Self {
        Self {
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            preview_limit,
            events,
            bash: None,
        }
    }

    pub(crate) async fn push(&mut self, stream: BashStream, bytes: &[u8]) {
        let (target, truncated) = match stream {
            BashStream::Stdout => (&mut self.stdout, &mut self.stdout_truncated),
            BashStream::Stderr => (&mut self.stderr, &mut self.stderr_truncated),
        };
        let keep = self
            .preview_limit
            .saturating_sub(target.len())
            .min(bytes.len());
        target.extend_from_slice(&bytes[..keep]);
        *truncated |= keep < bytes.len();
        if keep > 0
            && let Some(events) = self.events
        {
            events.emit(ProgressEvent::BashOutput {
                stream,
                bytes: bytes[..keep].to_vec(),
            });
        }
        if let Some(bash) = &mut self.bash {
            bash.push(bytes).await;
        }
    }

    async fn finish(self, code: i32) -> CommandOutput {
        CommandOutput {
            code,
            stdout: self.stdout,
            stderr: self.stderr,
            stdout_truncated: self.stdout_truncated,
            stderr_truncated: self.stderr_truncated,
            model_output: match self.bash {
                Some(bash) => Some(bash.finish().await),
                None => None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bash_capture_uses_one_budget_in_receive_order() {
        let mut capture = CommandCapture::new(MAX_BYTES, None);
        capture.bash = Some(BashCapture::new(
            Err("no space left on device"),
            &Runtime::Host,
        ));
        let stdout = b"stdout\n".repeat(1_000);
        let stderr = b"stderr\n".repeat(1_000);
        capture.push(BashStream::Stdout, &stdout).await;
        capture.push(BashStream::Stderr, &stderr).await;
        capture.push(BashStream::Stdout, b"last").await;
        let result = capture.finish(7).await;
        assert_eq!(result.code, 7);
        assert_eq!(result.stdout, [stdout, b"last".to_vec()].concat());
        assert_eq!(result.stderr, stderr);
        assert_eq!(
            result.model_output.unwrap(),
            format!(
                "{}{}last\n[Showing lines 2-2001 of 2001. Could not save the full output: no space left on device]",
                "stdout\n".repeat(999),
                "stderr\n".repeat(1_000)
            )
        );
    }
}
