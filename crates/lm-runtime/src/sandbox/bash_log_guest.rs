use std::{path::PathBuf, time::Duration};

use lm_core::BASH_LOG_DIR;
use microsandbox::{ExecHandle, Sandbox, sandbox::exec::ExecSink};
use tokio::time::timeout;
use uuid::Uuid;

const SCRIPT: &str = include_str!("bash_log_guest.sh");
const IO_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct GuestSpool<'a> {
    sandbox: &'a Sandbox,
    id: String,
    writer: Option<ExecHandle>,
    stdin: Option<ExecSink>,
}

impl<'a> GuestSpool<'a> {
    pub(super) fn new(sandbox: &'a Sandbox) -> Self {
        Self {
            sandbox,
            id: Uuid::new_v4().simple().to_string(),
            writer: None,
            stdin: None,
        }
    }

    async fn exec(&self, operation: &str, pipe: bool) -> Result<ExecHandle, String> {
        self.sandbox
            .exec_stream_with("/bin/sh", |exec| {
                let exec = exec.cwd("/").args([
                    "-c",
                    SCRIPT,
                    "lm-bash-log",
                    operation,
                    BASH_LOG_DIR,
                    &self.id,
                    "/",
                ]);
                if pipe {
                    exec.stdin_pipe()
                } else {
                    exec.stdin_null().timeout(IO_TIMEOUT)
                }
            })
            .await
            .map_err(|_| format!("could not start guest log {operation}"))
    }

    pub(super) async fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        timeout(IO_TIMEOUT, async {
            if self.writer.is_none() {
                let mut writer = self.exec("write", true).await?;
                self.stdin = writer.take_stdin();
                self.writer = Some(writer);
            }
            self.stdin
                .as_ref()
                .expect("writer uses piped stdin")
                .write(bytes)
                .await
                .map_err(|_| "guest log write failed".to_owned())
        })
        .await
        .map_err(|_| "guest log write timed out".to_owned())?
    }

    pub(super) async fn publish(&mut self) -> Result<PathBuf, String> {
        timeout(IO_TIMEOUT, async {
            // Every truncated stream has nonempty raw output.
            let stdin = self.stdin.as_ref().expect("spool has been written");
            stdin.close().await.map_err(|_| "guest log write failed")?;
            if !self
                .writer
                .as_mut()
                .expect("spool has been written")
                .wait()
                .await
                .is_ok_and(|status| status.success)
            {
                return Err("guest log write failed".to_owned());
            }
            self.writer = None;
            self.stdin = None;
            Ok(())
        })
        .await
        .map_err(|_| "finishing guest log write timed out".to_owned())??;
        self.run("publish").await?;
        Ok(PathBuf::from(BASH_LOG_DIR).join(format!("{}.log", self.id)))
    }

    pub(super) async fn discard(&mut self) -> bool {
        if let Some(writer) = &mut self.writer {
            let stopped = timeout(IO_TIMEOUT, async {
                let _ = writer.kill().await;
                matches!(
                    writer.wait().await,
                    Ok(_) | Err(microsandbox::MicrosandboxError::ExecFailed(_))
                )
            })
            .await
            .unwrap_or(false);
            self.writer = None;
            self.stdin = None;
            // A writer that has not stopped could create a file after unlink.
            if !stopped {
                return false;
            }
        }
        self.run("discard").await.is_ok()
    }

    async fn run(&self, operation: &str) -> Result<(), String> {
        let status = timeout(IO_TIMEOUT, async {
            let mut handle = self.exec(operation, false).await?;
            handle
                .wait()
                .await
                .map_err(|_| format!("guest log {operation} failed"))
        })
        .await
        .map_err(|_| format!("guest log {operation} timed out"))??;
        if status.success {
            Ok(())
        } else {
            Err(format!("guest log {operation} failed"))
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{
        fs,
        io::Write as _,
        os::unix::fs::symlink,
        path::Path,
        process::{Command, Stdio},
    };

    use super::SCRIPT;

    fn run(root: &Path, scratch: &Path, operation: &str, id: &str, bytes: &[u8]) -> bool {
        let mut child = Command::new("/bin/sh")
            .args(["-c", SCRIPT, "lm-bash-log", operation])
            .arg(scratch.join("lm-bash-logs"))
            .arg(id)
            .arg(root)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let written = child.stdin.take().unwrap().write_all(bytes);
        let success = child.wait().unwrap().success();
        if success {
            written.unwrap();
        }
        success
    }

    #[test]
    fn guest_writer_stages_raw_bytes_and_only_publishes_explicitly() {
        let temp = tempfile::tempdir().unwrap();
        let scratch = temp.path().canonicalize().unwrap();
        let logs = scratch.join("lm-bash-logs");
        let bytes = b"hello\x00\x80\xff\n".repeat(16 * 1024);
        assert!(run(&scratch, &scratch, "write", "first", &bytes));
        assert!(!logs.join("first.log").exists());
        assert!(run(&scratch, &scratch, "publish", "first", b""));
        assert_eq!(fs::read(logs.join("first.log")).unwrap(), bytes);
        assert!(run(&scratch, &scratch, "write", "second", b"partial"));
        assert!(run(&scratch, &scratch, "discard", "second", b""));
        assert_eq!(fs::read_dir(logs).unwrap().count(), 1);
    }

    #[test]
    fn guest_writer_rejects_symlinked_scratch_and_log_parents() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        let alias = root.join("alias");
        symlink(&outside, &alias).unwrap();
        assert!(!run(&root, &alias, "write", "first", b"output"));
        symlink(&outside, root.join("lm-bash-logs")).unwrap();
        for operation in ["write", "publish", "discard"] {
            assert!(!run(&root, &root, operation, "first", b""));
        }
        assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
    }
}
