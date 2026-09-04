//! Host-backed sandbox test double. Production builds never include this
//! module, which keeps host execution out of the microVM backend.

use std::{path::Path, process::Stdio, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::mpsc::UnboundedSender,
};

use crate::{
    event::{BashStream, ProgressEvent},
    sandbox::{CommandError, CommandOutput},
};

pub(crate) async fn run_shell(
    cwd: &Path,
    command_text: &str,
    timeout: Duration,
    max_output_bytes: usize,
    progress: Option<&UnboundedSender<ProgressEvent>>,
) -> Result<CommandOutput, CommandError> {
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
    let mut guard = ProcessGroupGuard(child.id());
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

async fn drain<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
    stream: BashStream,
    progress: Option<&UnboundedSender<ProgressEvent>>,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8 * 1024];
    let mut truncated = false;
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        let keep = limit.saturating_sub(bytes.len()).min(count);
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

struct ProcessGroupGuard(Option<u32>);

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
