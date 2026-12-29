use std::{
    fs::File,
    io::{self, Read, Write},
    os::fd::AsFd,
    sync::mpsc,
};

use lm_core::{Cancellation, Error, Result};
use microsandbox::{ExecEvent, MicrosandboxError};
use rustix::{
    event::{PollFd, PollFlags, poll},
    process::{Pid, getpgrp},
    termios::tcgetpgrp,
};
use tokio::sync::oneshot;

use super::{Runtime, SandboxStart, SandboxTurn, guest_path};

/// Run a guest command with raw standard streams and no agent session.
pub async fn exec_command(
    start: SandboxStart<'_>,
    argv: &[String],
    cancellation: &Cancellation,
) -> Result<u8> {
    let (program, args) = argv
        .split_first()
        .filter(|(p, _)| !p.is_empty())
        .ok_or_else(|| Error::Message("expected a guest executable".into()))?;
    let turn = SandboxTurn::start_cancellable(start, cancellation).await?;
    let result = tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(Error::Interrupted),
        result = turn.stream_command(program, args) => result,
    };
    if let Err(error) = turn.shutdown().await
        && !cancellation.is_cancelled()
    {
        let _ = writeln!(io::stderr(), "warning: stop sandbox: {error}");
    }
    result
}

impl SandboxTurn {
    async fn stream_command(&self, program: &str, args: &[String]) -> Result<u8> {
        let cwd = guest_path(&self.inner.cwd).map_err(Error::Sandbox)?;
        let mut handle = match &self.inner.runtime {
            Runtime::Microsandbox(sandbox) => sandbox
                .exec_stream_with(program, |exec| exec.args(args).cwd(cwd).stdin_pipe())
                .await
                .map_err(|e| Error::Sandbox(format!("start {program}: {e}")))?,
            #[cfg(test)]
            Runtime::Host => unreachable!("direct commands require a microVM"),
        };
        *self.inner.active_exec.lock().await = Some(handle.control());
        let output = Output::new(duplicate(io::stdout())?, duplicate(io::stderr())?);
        let stdin = handle.take_stdin().expect("piped stdin");
        let stop_input = Cancellation::new();
        let events = async {
            while let Some(event) = handle.recv().await {
                match event {
                    ExecEvent::Started { .. } => {}
                    ExecEvent::Stdout(_) | ExecEvent::Stderr(_) => output.write(event).await?,
                    ExecEvent::Exited { code } => {
                        *self.inner.active_exec.lock().await = None;
                        return Ok(code as u8);
                    }
                    ExecEvent::Failed(error) => {
                        return Err(Error::Sandbox(format!("run {program}: {error:?}")));
                    }
                    // A command may close stdin early and still produce output.
                    ExecEvent::StdinError(error) => {
                        if error.errno != Some(libc::EPIPE)
                            && error.errno_name.as_deref() != Some("EPIPE")
                        {
                            return Err(Error::Sandbox(format!(
                                "write guest stdin: {}",
                                error.message
                            )));
                        }
                        stop_input.cancel();
                    }
                }
            }
            Err(Error::Sandbox(
                "command stream ended without an exit status".into(),
            ))
        };
        run_duplex(stop_input.run_until_cancelled(forward_stdin(stdin)), events).await
    }
}

// Keep polling stdin during a blocked output write. EOF only finishes the
// input half, while guest exit or a transport error ends both halves.
async fn run_duplex(
    input: impl Future<Output = Option<Result<()>>>,
    events: impl Future<Output = Result<u8>>,
) -> Result<u8> {
    tokio::pin!(events);
    tokio::select! {
        result = input => {
            result.transpose()?;
            events.await
        }
        result = &mut events => result,
    }
}

fn duplicate(stream: impl AsFd) -> Result<File> {
    stream
        .as_fd()
        .try_clone_to_owned()
        .map(File::from)
        .map_err(|e| Error::Message(format!("duplicate stream descriptor: {e}")))
}

// Keep blocking writes off Tokio's pool, which waits for blocked tasks at
// shutdown. Acknowledge each chunk before accepting another to preserve order
// and backpressure. Use independent descriptors so cancellation holds no stdio lock.
struct Output(mpsc::Sender<(ExecEvent, oneshot::Sender<Result<()>>)>);

impl Output {
    fn new(mut stdout: File, mut stderr: File) -> Self {
        let (tx, rx) = mpsc::channel();
        let output = Self(tx);
        std::thread::spawn(move || {
            for (event, done) in rx {
                let (name, result) = match event {
                    ExecEvent::Stdout(data) => ("stdout", stdout.write_all(&data)),
                    ExecEvent::Stderr(data) => ("stderr", stderr.write_all(&data)),
                    _ => unreachable!("only output events are forwarded"),
                };
                let _ = done.send(result.map_err(|e| Error::Message(format!("write {name}: {e}"))));
            }
        });
        output
    }

    async fn write(&self, event: ExecEvent) -> Result<()> {
        let (done, result) = oneshot::channel();
        let stopped = || Error::Message("output thread stopped".into());
        self.0.send((event, done)).map_err(|_| stopped())?;
        result.await.map_err(|_| stopped())?
    }
}

// Pipes and files have no foreground group. Reading a controlling terminal
// from a background job would stop the entire job with SIGTTIN.
fn can_read_stdin(foreground: Option<Pid>) -> bool {
    foreground.is_none_or(|group| group == getpgrp())
}

async fn forward_stdin(sink: microsandbox::sandbox::exec::ExecSink) -> Result<()> {
    if !can_read_stdin(tcgetpgrp(io::stdin()).ok()) {
        return stdin_result(sink.close().await);
    }
    let mut input = Input::new(duplicate(io::stdin())?)
        .map_err(|e| Error::Message(format!("start stdin reader: {e}")))?;
    while let Some(chunk) = input.rx.recv().await {
        let bytes = chunk.map_err(|e| Error::Message(format!("read stdin: {e}")))?;
        if let Err(error) = sink.write(&bytes).await {
            return stdin_result(Err(error));
        }
    }
    stdin_result(sink.close().await)
}

// A terminal or an open pipe can be idle indefinitely. Closing the wake
// pipe interrupts poll, and closing the receiver releases a blocked send.
struct Input {
    rx: tokio::sync::mpsc::Receiver<io::Result<Vec<u8>>>,
    wake: Option<io::PipeWriter>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Input {
    fn new(mut source: File) -> io::Result<Self> {
        let (stop, wake) = io::pipe()?;
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let reader = std::thread::Builder::new().spawn(move || {
            let mut buf = [0; 16384];
            loop {
                let mut fds = [
                    PollFd::new(&source, PollFlags::IN),
                    PollFd::new(&stop, PollFlags::IN),
                ];
                let read = match poll(&mut fds, None) {
                    Ok(_) if !fds[1].revents().is_empty() => break,
                    Ok(_) => source.read(&mut buf),
                    Err(e) => Err(e.into()),
                };
                let chunk = match read {
                    Ok(0) => break,
                    Ok(n) => buf[..n].to_vec(),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = tx.blocking_send(Err(e));
                        break;
                    }
                };
                if tx.blocking_send(Ok(chunk)).is_err() {
                    break;
                }
            }
        })?;
        Ok(Self {
            rx,
            wake: Some(wake),
            reader: Some(reader),
        })
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.rx.close();
        self.wake.take();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn stdin_result(result: std::result::Result<(), MicrosandboxError>) -> Result<()> {
    match result {
        // Microsandbox 0.8 closes the input window before delivering the
        // corresponding StdinError or exit event. Let the event decide.
        Err(MicrosandboxError::Runtime(message)) if message == "execution stdin closed" => Ok(()),
        other => other.map_err(|e| Error::Sandbox(format!("forward guest stdin: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn idle_reader_releases_stdin_for_the_next_command() {
        let (reader, mut writer) = io::pipe().unwrap();
        let mut input = Input::new(duplicate(&reader).unwrap()).unwrap();
        writer.write_all(b"first").unwrap();
        assert_eq!(input.rx.recv().await.unwrap().unwrap(), b"first");
        drop(input);

        writer.write_all(b"second").unwrap();
        drop(writer);
        let mut next = Input::new(duplicate(reader).unwrap()).unwrap();
        assert_eq!(next.rx.recv().await.unwrap().unwrap(), b"second");
        assert!(next.rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn input_progresses_while_output_is_blocked() {
        let (started, writing) = oneshot::channel();
        let (sent, received) = oneshot::channel();
        let input = async {
            writing.await.unwrap();
            sent.send(()).unwrap();
            Some(Ok(()))
        };
        let events = async {
            started.send(()).unwrap();
            received.await.unwrap();
            Ok(42)
        };
        let status = tokio::time::timeout(Duration::from_secs(2), run_duplex(input, events))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status, 42);
    }

    #[test]
    fn only_background_terminals_skip_stdin() {
        let (pipe, _) = io::pipe().unwrap();
        assert!(can_read_stdin(tcgetpgrp(pipe).ok()));
        assert!(can_read_stdin(Some(getpgrp())));
        let other = Pid::from_raw(getpgrp().as_raw_nonzero().get() + 1).unwrap();
        assert!(!can_read_stdin(Some(other)));
    }

    #[test]
    fn stdin_transport_errors_are_reported() {
        let failure = MicrosandboxError::Runtime("connection lost".into());
        assert!(
            stdin_result(Err(failure))
                .unwrap_err()
                .to_string()
                .contains("connection lost")
        );
        assert!(
            stdin_result(Err(MicrosandboxError::Runtime(
                "execution stdin closed".into()
            )))
            .is_ok()
        );
    }

    #[tokio::test]
    async fn blocked_output_does_not_prevent_cancellation() {
        let (mut reader, writer) = io::pipe().unwrap();
        let file = duplicate(writer).unwrap();
        let output = Output::new(file.try_clone().unwrap(), file);
        let cancellation = Cancellation::new();
        let trigger = cancellation.clone();
        let (release, wait) = mpsc::channel::<()>();
        let consumer = std::thread::spawn(move || {
            reader.read_exact(&mut [0]).unwrap();
            trigger.cancel();
            // Release the writer even if the runtime thread blocks.
            let _ = wait.recv_timeout(Duration::from_secs(2));
        });
        let chunk = ExecEvent::Stdout(vec![0; 1024 * 1024].into());
        tokio::select! {
            _ = cancellation.cancelled() => {}
            result = output.write(chunk) => panic!("write returned before cancellation: {result:?}"),
        }
        drop(release);
        consumer.join().unwrap();
    }

    #[tokio::test]
    async fn output_preserves_order_and_reports_broken_pipes() {
        let (mut reader, writer) = io::pipe().unwrap();
        let file = duplicate(writer).unwrap();
        let output = Output::new(file.try_clone().unwrap(), file);
        output
            .write(ExecEvent::Stdout(b"out".as_slice().into()))
            .await
            .unwrap();
        output
            .write(ExecEvent::Stderr(b"err".as_slice().into()))
            .await
            .unwrap();
        let mut bytes = [0; 6];
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"outerr");
        drop(reader);
        assert!(
            output
                .write(ExecEvent::Stdout(b"x".as_slice().into()))
                .await
                .is_err()
        );
    }
}
