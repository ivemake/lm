//! Host-backed sandbox test double. Production builds never include this
//! module, which keeps host execution out of the microVM backend.

use std::{path::Path, process::Stdio, time::Duration};

use tokio::io::AsyncReadExt;

use lm_core::BashStream;

use crate::sandbox::{CommandCapture, CommandError};

pub(crate) async fn run_shell(
    cwd: &Path,
    command_text: &str,
    timeout: Duration,
    capture: &mut CommandCapture<'_>,
) -> Result<i32, CommandError> {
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
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|error| CommandError::Message(format!("start shell: {error}")))?;
    let mut guard = ProcessGroupGuard(child.id());
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let completed = tokio::time::timeout(timeout, async {
        let mut stdout_buffer = [0; 8 * 1024];
        let mut stderr_buffer = [0; 8 * 1024];
        let (mut stdout_open, mut stderr_open) = (true, true);
        while stdout_open || stderr_open {
            tokio::select! {
                result = stdout.read(&mut stdout_buffer), if stdout_open => {
                    let count = result.map_err(|error| CommandError::Message(format!("read stdout: {error}")))?;
                    stdout_open = count != 0;
                    if stdout_open {
                        capture.push(BashStream::Stdout, &stdout_buffer[..count]).await;
                    }
                }
                result = stderr.read(&mut stderr_buffer), if stderr_open => {
                    let count = result.map_err(|error| CommandError::Message(format!("read stderr: {error}")))?;
                    stderr_open = count != 0;
                    if stderr_open {
                        capture.push(BashStream::Stderr, &stderr_buffer[..count]).await;
                    }
                }
            }
        }
        child.wait().await.map_err(|error| CommandError::Message(format!("wait for shell: {error}")))
    }).await;
    match completed {
        Ok(status) => {
            let status = status?;
            guard.0 = None;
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
            Ok(code)
        }
        Err(_) => {
            drop(guard);
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(CommandError::Timeout)
        }
    }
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
