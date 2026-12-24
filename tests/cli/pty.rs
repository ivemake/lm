use std::{
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
};

pub(super) struct Pty {
    root: tempfile::TempDir,
}

impl Pty {
    pub(super) fn new() -> Option<Self> {
        if Command::new("script").arg("--version").output().is_err() {
            eprintln!("skipping PTY test: util-linux script is not installed");
            return None;
        }
        Some(Self {
            root: tempfile::tempdir_in("/tmp").unwrap(),
        })
    }

    pub(super) fn root(&self) -> &Path {
        self.root.path()
    }

    pub(super) fn command(&self, script: &str) -> Command {
        let mut run = Command::new("timeout");
        run.args(["-k", "2", "10", "script", "-qec", script, "/dev/null"])
            .env("SHELL", "/bin/sh")
            .env("LM_BIN", assert_cmd::cargo::cargo_bin!("lm"))
            .env("HOME", self.root())
            .env("TMPDIR", "/tmp")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("LM_SHELL_ID")
            .current_dir(self.root());
        run
    }
}

fn read_until_prompt(tty: &mut impl Read, prompt: &[u8]) -> Vec<u8> {
    let mut screen = Vec::new();
    while !screen.ends_with(prompt) {
        let mut byte = [0];
        assert_eq!(
            tty.read(&mut byte).unwrap(),
            1,
            "{}",
            String::from_utf8_lossy(&screen)
        );
        screen.push(byte[0]);
    }
    screen
}

#[test]
fn interactive_switch_restores_terminal_and_only_publishes_confirmed_sessions() {
    let Some(pty) = Pty::new() else { return };
    let root = pty.root();
    let date = "2026-01-01T00:00:00Z";
    let first = super::seed_named_session(root, 1, date, Some(date));
    let second = super::seed_named_session(root, 2, date, Some(date));
    super::select(root, &first);

    let exercise = |keys: Option<&[u8]>, code: i32, remove_first: bool, expected: Option<&str>| {
        let mut child = pty
            .command(
                r#"
            stty rows 8 cols 80
            stty -g >before
            sh -c 'echo $$ >pid; exec "$LM_BIN" switch' >answer
            rc=$?
            stty -g >after
            exit "$rc"
        "#,
            )
            .env("LM_SHELL_ID", super::SHELL.with(|shell| shell.id.clone()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut tty = child.stdout.take().unwrap();
        let mut screen = read_until_prompt(&mut tty, b"Prompt 2 sanitized");
        let initial = String::from_utf8_lossy(&screen);
        assert!(initial.contains("❯ ") && initial.contains("2/2"));
        if remove_first {
            std::fs::remove_file(root.join(".lm/sessions").join(&first).join("log.jsonl")).unwrap();
        }
        if let Some(keys) = keys {
            child.stdin.as_mut().unwrap().write_all(keys).unwrap();
        } else {
            use nix::{
                sys::signal::{Signal, kill},
                unistd::Pid,
            };
            let pid = std::fs::read_to_string(root.join("pid")).unwrap();
            kill(Pid::from_raw(pid.trim().parse().unwrap()), Signal::SIGTERM).unwrap();
        }
        tty.read_to_end(&mut screen).unwrap();
        assert_eq!(
            child.wait().unwrap().code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&screen)
        );
        let screen = String::from_utf8_lossy(&screen);
        assert!(screen.contains("● Prompt "));
        assert!(screen.contains("↑↓ navigate  ↵ switch  esc cancel"));
        assert!(screen.contains("\x1b[?2004h"));
        let (_, restored) = screen.split_once("\x1b[?2004l\x1b[?1049l").unwrap();
        if let Some(id) = expected {
            assert_eq!(restored.trim(), format!("Switched to {id}"));
        } else {
            assert!(!screen.contains("Switched to "));
        }
        assert_eq!(
            std::fs::read(root.join("before")).unwrap(),
            std::fs::read(root.join("after")).unwrap()
        );
        assert!(std::fs::read(root.join("answer")).unwrap().is_empty());
    };
    let run = |keys: &[u8], code, remove_first, expected: Option<&str>| {
        exercise(Some(keys), code, remove_first, expected);
    };
    run(b"\x1b[200~prompt 2\rsanitized\x1b[201~\x1b", 0, false, None);
    super::assert_selected(root, &first);
    run(
        b"\x1b[200~prompt\r\n  \t2\x1b[201~\r",
        0,
        false,
        Some(&second),
    );
    super::assert_selected(root, &second);
    run(b"x\r\x7fPROMPT 2\r", 0, false, Some(&second));
    super::assert_selected(root, &second);
    run(b"rompt 1\x01p\r", 0, false, Some(&first)); // Ctrl+A, insert at start
    run(b"prompt 1\x172\r", 0, false, Some(&second)); // Ctrl+W
    run(b"prompt 2\x1bb\x1bd1\r", 0, false, Some(&first)); // Alt+B, Alt+D
    run(
        b"prompt 1\x01\x1bf\x1bf\x1b\x7f2\r",
        0,
        false,
        Some(&second),
    ); // Ctrl+A, Alt+F twice, Alt+Backspace
    run(b"prompt\x0e\x10\r", 0, false, Some(&first)); // Ctrl+N, Ctrl+P
    super::assert_selected(root, &first);
    run(b"prompt\x0e\r", 0, false, Some(&second)); // Ctrl+N
    super::assert_selected(root, &second);
    run(b"\x10\x0e\r", 0, false, Some(&first)); // Wrap twice
    run(b"\x10\r", 0, false, Some(&second)); // Wrap to the last match
    run(b"\x1b", 0, false, None);
    super::assert_selected(root, &second);
    run(b"\x03", 130, false, None);
    super::assert_selected(root, &second);
    exercise(None, 130, false, None);
    super::assert_selected(root, &second);
    run(b"\r", 1, true, None);
    super::assert_selected(root, &second);
}

#[test]
fn interactive_switch_with_no_sessions_exits_without_prompting() {
    let Some(pty) = Pty::new() else { return };
    std::fs::create_dir_all(pty.root().join(".lm/sessions")).unwrap();
    let output = pty
        .command(r#""$LM_BIN" switch >answer"#)
        .env("LM_SHELL_ID", super::SHELL.with(|shell| shell.id.clone()))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "No sessions found."
    );
    assert!(std::fs::read(pty.root().join("answer")).unwrap().is_empty());
}

#[test]
fn interactive_switch_skips_busy_sessions() {
    let Some(pty) = Pty::new() else { return };
    let root = pty.root();
    let date = "2026-01-01T00:00:00Z";
    let busy = super::seed_named_session(root, 1, date, Some(date));
    let lock = std::fs::File::create(root.join(".lm/sessions").join(busy).join(".lock")).unwrap();
    lock.lock().unwrap();
    let run = || {
        let mut command = pty.command(r#"stty rows 8 cols 80; "$LM_BIN" switch"#);
        command.env("LM_SHELL_ID", super::SHELL.with(|shell| shell.id.clone()));
        command
    };
    let output = run().output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("No sessions available"));

    let available = super::seed_named_session(root, 2, date, Some(date));
    let mut child = run()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    read_until_prompt(child.stdout.as_mut().unwrap(), b"Prompt 2 sanitized");
    child.stdin.as_mut().unwrap().write_all(b"\r").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let screen = String::from_utf8_lossy(&output.stdout);
    assert!(screen.contains("skipped busy sessions: 1"), "{screen}");
    super::assert_selected(root, &available);

    // A writer can acquire the first session after the picker has rendered it.
    lock.unlock().unwrap();
    let mut child = run()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    read_until_prompt(child.stdout.as_mut().unwrap(), b"Prompt 1 sanitized");
    lock.lock().unwrap();
    child.stdin.as_mut().unwrap().write_all(b"\r").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let screen = String::from_utf8_lossy(&output.stdout);
    assert!(screen.contains("is busy"), "{screen}");
    super::assert_selected(root, &available);
}
