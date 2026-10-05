use std::time::Duration;

use microsandbox::ExecEvent;

use crate::event::{BashStream, EventSink, ProgressEvent};

use super::{CLEANUP_TIMEOUT, CommandError, CommandOutput, Runtime, SandboxTurn, guest_path};

impl SandboxTurn {
    pub(crate) async fn run_shell(
        &self,
        command: &str,
        timeout: Duration,
        max_output_bytes: usize,
        events: Option<&EventSink>,
    ) -> std::result::Result<CommandOutput, CommandError> {
        match &self.inner.runtime {
            Runtime::Microsandbox(sandbox) => {
                let cwd = guest_path(&self.inner.cwd).map_err(CommandError::Message)?;
                let mut handle = sandbox
                    .shell_stream_with(command, |exec| exec.cwd(cwd).stdin_null())
                    .await
                    .map_err(|error| CommandError::Message(format!("start shell: {error}")))?;
                let control = handle.control();
                *self.inner.active_exec.lock().await = Some(control.clone());
                let result = tokio::time::timeout(
                    timeout,
                    collect_bounded(&mut handle, max_output_bytes, events),
                )
                .await;
                *self.inner.active_exec.lock().await = None;
                match result {
                    Ok(result) => result,
                    Err(_) => {
                        let _ = control.kill().await;
                        let _ = tokio::time::timeout(CLEANUP_TIMEOUT, handle.wait()).await;
                        Err(CommandError::Timeout)
                    }
                }
            }
            #[cfg(test)]
            Runtime::Host => {
                crate::sandbox_host::run_shell(
                    &self.inner.cwd,
                    command,
                    timeout,
                    max_output_bytes,
                    events,
                )
                .await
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

async fn collect_bounded(
    handle: &mut microsandbox::ExecHandle,
    max_output_bytes: usize,
    events: Option<&EventSink>,
) -> std::result::Result<CommandOutput, CommandError> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut stdout_truncated = false;
    let mut stderr_truncated = false;
    while let Some(event) = handle.recv().await {
        match event {
            ExecEvent::Started { .. } => {}
            ExecEvent::Stdout(bytes) => {
                let kept =
                    append_bounded(&mut stdout, &bytes, max_output_bytes, &mut stdout_truncated);
                send_bash_output(events, BashStream::Stdout, &bytes[..kept]);
            }
            ExecEvent::Stderr(bytes) => {
                let kept =
                    append_bounded(&mut stderr, &bytes, max_output_bytes, &mut stderr_truncated);
                send_bash_output(events, BashStream::Stderr, &bytes[..kept]);
            }
            ExecEvent::Exited { code } => {
                return Ok(CommandOutput {
                    code,
                    stdout,
                    stderr,
                    stdout_truncated,
                    stderr_truncated,
                });
            }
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

fn append_bounded(target: &mut Vec<u8>, bytes: &[u8], limit: usize, truncated: &mut bool) -> usize {
    let remaining = limit.saturating_sub(target.len());
    let keep = remaining.min(bytes.len());
    target.extend_from_slice(&bytes[..keep]);
    *truncated |= keep < bytes.len();
    keep
}

fn send_bash_output(events: Option<&EventSink>, stream: BashStream, bytes: &[u8]) {
    if !bytes.is_empty()
        && let Some(events) = events
    {
        events.emit(ProgressEvent::BashOutput {
            stream,
            bytes: bytes.to_vec(),
        });
    }
}
