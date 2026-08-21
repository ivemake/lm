use std::{path::Path, process::Stdio, time::Duration};

use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};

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

#[derive(Debug)]
struct Captured {
    bytes: Vec<u8>,
    truncated: bool,
}

async fn drain<R>(mut reader: R) -> std::io::Result<Captured>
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
        let remaining = MAX_OUTPUT_BYTES.saturating_sub(bytes.len());
        let keep = remaining.min(count);
        bytes.extend_from_slice(&buffer[..keep]);
        truncated |= keep < count;
    }
    Ok(Captured { bytes, truncated })
}

pub async fn run(cwd: &Path, args: BashArgs) -> std::result::Result<String, String> {
    if args.command.trim().is_empty() {
        return Err("command cannot be empty".into());
    }
    if args.timeout_seconds == 0 || args.timeout_seconds > MAX_TIMEOUT_SECONDS {
        return Err(format!(
            "timeout_seconds must be between 1 and {MAX_TIMEOUT_SECONDS}"
        ));
    }

    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .arg("-lc")
        .arg(&args.command)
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
        .map_err(|error| format!("start shell: {error}"))?;
    let pid = child.id();
    let mut process_group = ProcessGroupGuard::new(pid);
    let stdout = child
        .stdout
        .take()
        .ok_or("failed to capture shell stdout")?;
    let stderr = child
        .stderr
        .take()
        .ok_or("failed to capture shell stderr")?;
    let timeout = Duration::from_secs(args.timeout_seconds);
    let completed = tokio::time::timeout(timeout, async {
        let (status, stdout, stderr) = tokio::join!(child.wait(), drain(stdout), drain(stderr));
        (status, stdout, stderr)
    })
    .await;
    let (status, stdout, stderr) = match completed {
        Ok((status, stdout, stderr)) => {
            process_group.disarm();
            (
                status.map_err(|error| format!("wait for shell: {error}"))?,
                stdout.map_err(|error| format!("read stdout: {error}"))?,
                stderr.map_err(|error| format!("read stderr: {error}"))?,
            )
        }
        Err(_) => {
            process_group.kill();
            let _ = child.kill().await;
            let _ = child.wait().await;
            process_group.disarm();
            return Err(format!(
                "status: timed out after {}s\nstdout:\n[discarded after timeout]\nstderr:\n[discarded after timeout]",
                args.timeout_seconds
            ));
        }
    };

    let succeeded = status.success();
    let mut result = String::new();
    match status.code() {
        Some(code) => result.push_str(&format!("status: {code}\n")),
        None => result.push_str("status: terminated by signal\n"),
    }

    result.push_str("stdout:\n");
    result.push_str(&String::from_utf8_lossy(&stdout.bytes));
    if stdout.truncated {
        result.push_str("\n[stdout truncated]");
    }
    if !result.ends_with('\n') {
        result.push('\n');
    }
    result.push_str("stderr:\n");
    result.push_str(&String::from_utf8_lossy(&stderr.bytes));
    if stderr.truncated {
        result.push_str("\n[stderr truncated]");
    }
    if succeeded { Ok(result) } else { Err(result) }
}

struct ProcessGroupGuard {
    pid: Option<u32>,
}

impl ProcessGroupGuard {
    fn new(pid: Option<u32>) -> Self {
        Self { pid }
    }

    fn kill(&self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }

    fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn background_descendants_cannot_bypass_timeout() {
        let started = std::time::Instant::now();
        let output = run(
            Path::new("."),
            BashArgs {
                command: "sleep 30 & echo started".into(),
                timeout_seconds: 1,
            },
        )
        .await
        .unwrap_err();
        assert!(output.contains("timed out after 1s"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn captures_status_and_both_streams() {
        let output = run(
            Path::new("."),
            BashArgs {
                command: "echo out; echo err >&2; exit 7".into(),
                timeout_seconds: 5,
            },
        )
        .await
        .unwrap_err();
        assert!(output.contains("status: 7"));
        assert!(output.contains("stdout:\nout"));
        assert!(output.contains("stderr:\nerr"));
    }
}
