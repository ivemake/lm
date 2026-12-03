//! Exercise the real input reader and terminal guard in a controlling PTY.
//! `script` supplies the PTY without a test-only terminal/FFI dependency.
use super::*;
use std::{
    fs,
    io::Read,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
};

#[test]
fn agent_fixture() {
    let Some(marker) = std::env::var_os("LM_TERMINAL_PTY_FIXTURE") else {
        return;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime
        .block_on(drive(
            ScreenMode::Alternate,
            Cancellation::new(),
            |events, cancellation| async move {
                let answer: String = (0..60).map(|i| format!("transcript line {i}\n")).collect();
                events.emit(ProgressEvent::TextDelta(answer.clone()));
                while !std::path::Path::new(&marker).exists() {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(10)) => {},
                        _ = cancellation.cancelled() => return Err(Error::Interrupted),
                    }
                }
                events.emit(ProgressEvent::FinalResponse(answer.clone()));
                Ok(answer.into())
            },
        ))
        .unwrap();
    assert!(!crossterm::terminal::is_raw_mode_enabled().unwrap());
    println!("PTY_DRIVER_RETURNED");
}

struct Session {
    child: Child,
    marker: PathBuf,
    chunks: mpsc::Receiver<Vec<u8>>,
    output: Vec<u8>,
}

impl Session {
    fn read_until(&mut self, text: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !String::from_utf8_lossy(&self.output).contains(text) {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let chunk = self.chunks.recv_timeout(remaining).unwrap_or_else(|error| {
                panic!(
                    "waiting for {text:?}: {error}; output: {:?}",
                    String::from_utf8_lossy(&self.output)
                )
            });
            self.output.extend(chunk);
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        let input = self.child.stdin.as_mut().unwrap();
        input.write_all(bytes).unwrap();
        input.flush().unwrap();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.marker);
    }
}

#[test]
fn real_terminal_scrolling_review_and_restoration() {
    if Command::new("script").arg("--version").output().is_err() {
        eprintln!("skipping PTY test: util-linux script is not installed");
        return;
    }
    let marker = std::env::temp_dir().join(format!(
        "lm-terminal-pty-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    let executable = std::env::current_exe().unwrap();
    let quoted_executable = executable.to_string_lossy().replace('\'', "'\\''");
    let command = format!(
        "stty rows 8 cols 80; saved=$(stty -g); '{quoted_executable}' --exact ui_driver::pty_tests::agent_fixture --nocapture; result=$?; test \"$saved\" = \"$(stty -g)\" && printf '\\nPTY_TERMINAL_RESTORED\\n'; exit $result"
    );
    let mut child = Command::new("script")
        .args(["--quiet", "--return", "--command", &command, "/dev/null"])
        .env("LM_TERMINAL_PTY_FIXTURE", &marker)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = child.stdout.take().unwrap();
    let (sender, chunks) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(count) = output.read(&mut buffer) {
            if count == 0 || sender.send(buffer[..count].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut session = Session {
        child,
        marker,
        chunks,
        output: Vec::new(),
    };
    session.read_until("transcript line 59");
    session.send(b"\x1b[5~"); // PgUp detaches using the real Crossterm decoder.
    session.read_until("Reviewing output");
    fs::write(&session.marker, b"finish").unwrap();
    session.read_until("Session finished");
    assert!(session.child.try_wait().unwrap().is_none());
    // Wheel down and PgDown reattach, but completed review remains open.
    session.send(b"\x1b[<65;1;1M\x1b[6~");
    std::thread::sleep(Duration::from_millis(100));
    assert!(session.child.try_wait().unwrap().is_none());
    session.send(b"q");
    session.read_until("PTY_TERMINAL_RESTORED");
    assert!(session.child.wait().unwrap().success());
    let output = String::from_utf8_lossy(&session.output);
    assert!(output.contains("PTY_DRIVER_RETURNED"));
    assert_eq!(output.matches("\x1b[?1049h").count(), 1);
    assert_eq!(output.matches("\x1b[?1049l").count(), 1);
    assert!(output.contains("\x1b[?1000h"));
    assert!(output.contains("\x1b[?1000l"));
}
