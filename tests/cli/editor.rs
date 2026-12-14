//! Exercise prompt composition with a real controlling terminal.
use std::{fs, path::Path, process::Command};

struct Pty {
    root: tempfile::TempDir,
}

impl Pty {
    fn new() -> Option<Self> {
        if Command::new("script").arg("--version").output().is_err() {
            eprintln!("skipping PTY test: util-linux script is not installed");
            return None;
        }
        Some(Self {
            root: tempfile::tempdir_in("/tmp").unwrap(),
        })
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn command(&self, script: &str) -> Command {
        let mut run = Command::new("timeout");
        run.args(["-k", "2", "10", "script", "-qec", script, "/dev/null"])
            .env("LM_BIN", assert_cmd::cargo::cargo_bin!("lm"))
            .env("HOME", self.root())
            .env("TMPDIR", "/tmp")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("LM_SHELL_ID")
            .current_dir(self.root());
        run
    }

    fn mock_editor(&self, script: &str, action: &str) -> Command {
        fs::write(self.root().join("mock editor"), MOCK_EDITOR).unwrap();
        let mut run = self.command(script);
        run.env("EDITOR", "sh './mock editor' --wait")
            .env("ACTION", action);
        run
    }

    #[track_caller]
    fn assert_draft_exit(&self, args: &str, action: &str, exit_code: i32, diagnostic: &str) {
        let output = self.mock_editor(
            &format!(r#"stty -g >original-tty; "$LM_BIN" {args} >answer; rc=$?; stty -g >final-tty; exit $rc"#),
            action,
        )
        .output()
        .unwrap();
        let tty = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.status.code(),
            Some(exit_code),
            "{args} ({action}): {tty}"
        );
        assert!(
            tty.contains("editor-on-tty") && tty.contains(diagnostic),
            "{args} ({action}): {tty}"
        );
        assert_eq!(self.read("original-tty"), self.read("final-tty"));
        assert!(fs::read(self.root().join("answer")).unwrap().is_empty());
        self.assert_draft_removed();
        assert!(!self.root().join(".lm").exists());
    }

    #[track_caller]
    fn assert_draft_removed(&self) {
        let path = self.read("draft-path");
        assert!(!Path::new(&path).exists(), "draft still exists: {path}");
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.root().join(name)).unwrap()
    }
}

#[test]
fn sandbox_startup_failure_does_not_show_the_heading() {
    let Some(pty) = Pty::new() else { return };
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let output = pty
        .command(r#""$LM_BIN" -m openai/test -L "$PORT" PRIVATE_PROMPT >answer"#)
        .env("PORT", &port)
        .output()
        .unwrap();
    let tty = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{tty}");
    assert!(
        tty.contains(&format!("publish TCP port {port}:{port}")),
        "{tty}"
    );
    assert!(!tty.contains("Context:"), "{tty}");
    assert!(!tty.contains("PRIVATE_PROMPT"), "{tty}");
    assert!(pty.read("answer").is_empty());
}

#[test]
fn editor_owns_tty_and_validates_replacement_before_starting_a_turn() {
    let Some(pty) = Pty::new() else { return };
    let templates = pty.root().join(".config/lm/templates");
    fs::create_dir_all(&templates).unwrap();
    fs::write(
        templates.join("implement.md"),
        "---\ndescription: hidden\n---\nImplement $1\n",
    )
    .unwrap();

    let header =
        "---\n# Optional settings: template, model, effort, write, to-host, to-guest, mounts.\n";
    for (args, action, diagnostic, expected_seed) in [
        ("", "blank", "empty prompt", "---\n"),
        (
            "-a ignored.pdf -w -e high",
            "blank",
            "empty prompt",
            "effort: high\nwrite: true\n---\n",
        ),
        (
            "-i 'literal seed'",
            "rename",
            "guest port 1",
            "---\nliteral seed",
        ),
        (
            "--edit -t implement 'the plan'",
            "template",
            "no model configured",
            "---\nImplement the plan\n",
        ),
        ("", "select", "template \"missing\" not found", "---\n"),
        ("--new", "fail", "editor exited", "---\n"),
        ("", "fifo", "saved draft is not a regular file", "---\n"),
    ] {
        pty.assert_draft_exit(args, action, 1, diagnostic);
        assert_eq!(
            pty.read("seed"),
            format!("{header}{expected_seed}"),
            "{args} ({action})"
        );
    }
}

#[test]
fn provider_check_uses_the_model_saved_by_the_editor() {
    let Some(pty) = Pty::new() else { return };
    pty.assert_draft_exit(
        "--edit --model openai/test seed",
        "model",
        1,
        "unknown model provider \"typo-provider\"",
    );
    pty.assert_draft_exit(
        "--edit --model typo-provider/test seed",
        "clear-model",
        1,
        "no model configured",
    );
}

#[test]
fn bash_keeps_the_previous_selection_when_the_editor_is_cancelled() {
    let Some(pty) = Pty::new() else { return };
    super::seed_status_session(pty.root(), &[]);
    let output = pty
        .mock_editor(
            r#"exec bash --noprofile --norc -c '
        set -eu
        export PATH="${LM_BIN%/*}:$PATH"
        eval "$(command lm shell init bash)"
        lm switch "$FIRST"
        stty -g >original-tty
        status=0
        lm --new >answer || status=$?
        [[ $status == 130 ]]
        stty -g >final-tty
        lm history
    '"#,
            "INT",
        )
        .env("FIRST", super::STATUS_SESSION)
        .output()
        .unwrap();
    let tty = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success()
            && tty.contains("interrupted")
            && tty.contains(super::STATUS_SESSION),
        "{tty}"
    );
    assert_eq!(pty.read("original-tty"), pty.read("final-tty"));
    assert!(pty.read("answer").is_empty());
    assert_eq!(
        fs::read_dir(pty.root().join(".lm/sessions"))
            .unwrap()
            .count(),
        1
    );
    pty.assert_draft_removed();
}

#[test]
fn editor_cancellation_kills_descendants_and_restores_tty() {
    let Some(pty) = Pty::new() else { return };
    for signal in ["INT", "TERM", "HUP"] {
        pty.assert_draft_exit("", signal, 130, "interrupted");
        let pid = pty.read("child-pid");
        // An orphan may briefly be a zombie until the system reaps it.
        if let Ok(stat) = fs::read_to_string(format!("/proc/{}/stat", pid.trim())) {
            assert_eq!(
                stat.split_whitespace().nth(2),
                Some("Z"),
                "{signal}: {stat}"
            );
        }
        fs::remove_file(pty.root().join("child-ready")).unwrap();
    }
}

#[test]
fn stopped_editor_resumes_only_when_the_pipeline_regains_the_tty() {
    let Some(pty) = Pty::new() else { return };
    // Both `fg` and `kill %1` continue the stopped pipeline. Only `fg`
    // gives it the terminal back and should resume the editor.
    for (after_stop, diagnostic) in [
        ("fg %1 && test -f resumed", "empty prompt"),
        (
            "kill %1 && { wait -f %1; test ! -f resumed; }",
            "interrupted",
        ),
    ] {
        let output = pty.mock_editor(&format!(r#"exec bash --noprofile --norc -mic '
            rm -f resumed; stty -g >original-tty
            "$LM_BIN" -i seed | tee answer
            test ! -f resumed && {after_stop} || exit 1
            set -- $(</proc/$$/stat)
            test "$5" = "$8" && test ! -e /proc/$(<editor-pid) && test "$(stty -g)" = "$(cat original-tty)"
        '"#), "suspend")
        .output()
        .unwrap();
        let tty = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && tty.contains(diagnostic), "{tty}");
        pty.assert_draft_removed();
    }
}

#[test]
fn editor_exit_is_observed_when_lm_inherits_ignored_sigchld() {
    let Some(pty) = Pty::new() else { return };
    // At exec, a caught signal resets to default but an ignored one stays
    // ignored. Check the editor's inherited disposition as well as its exit
    // status so this test does not depend on which process runs first.
    let output = pty
        .command(r#"exec env --default-signal=CHLD --ignore-signal=CHLD "$LM_BIN" -i seed"#)
        .env("EDITOR", "env --list-signal-handling true")
        .output()
        .unwrap();
    let tty = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{tty}");
    assert!(
        tty.contains("no model configured") && !tty.contains("CHLD"),
        "{tty}"
    );
}

#[test]
fn draft_tmpdir_must_be_outside_the_enclosing_workspace() {
    let Some(pty) = Pty::new() else { return };
    let nested = pty.root().join("src");
    fs::create_dir(&nested).unwrap();
    fs::create_dir(pty.root().join(".lm")).unwrap();
    let outside = tempfile::tempdir_in("/tmp").unwrap();
    let link = outside.path().join("linked-tmp");
    std::os::unix::fs::symlink(pty.root(), &link).unwrap();
    let output = pty
        .command(r#"exec "$LM_BIN" -i seed"#)
        .current_dir(nested)
        .env("TMPDIR", link)
        .env("EDITOR", "false")
        .output()
        .unwrap();
    let tty = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{tty}");
    assert!(tty.contains("TMPDIR outside the workspace"), "{tty}");
}

#[test]
fn sigterm_returns_to_its_normal_disposition_after_draft_cleanup() {
    let Some(pty) = Pty::new() else { return };
    // Hold the session lock so we can signal an edited invocation strictly
    // after draft cleanup and before any sandbox or provider is needed.
    fs::create_dir_all(pty.root().join(".lm/sessions")).unwrap();
    let lock = fs::File::create(pty.root().join(".lm/.lock")).unwrap();
    lock.lock().unwrap();
    let output = pty
        .command(
            r#"
        env --default-signal=TERM "$LM_BIN" -i -m openai/test seed </dev/null & p=$!
        until ls -l /proc/$p/fd | grep -q '/.lm/.lock$'; do kill -0 "$p" || exit 1; sleep 0.01; done
        kill -TERM "$p"; wait "$p"
    "#,
        )
        .env("EDITOR", "true")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(143), "{output:?}");
}

const MOCK_EDITOR: &str = r#"set -eu
[ "$1" = --wait ] && [ -t 0 ] && [ -t 1 ] && [ -t 2 ] || exit 3
[ "$(stty -g)" = "$(cat original-tty)" ] || exit 4
[ "$(stat -c %a "$2")" = 600 ] || exit 5
[ "$(stat -c %a "${2%/*}")" = 700 ] || exit 6
awk '{ exit !($5 == $8) }' "/proc/$$/stat" || exit 7
printf 'editor-on-tty\n'
printf '%s' "$2" > draft-path
cp "$2" seed
case "$ACTION" in
  rename) printf '%s\n' '---' 'to-guest: ["1:2", "1:3"]' '---' 'edited' > "$2.new"; mv "$2.new" "$2";;
  template) rm .config/lm/templates/implement.md; printf '%s\n' 'Additional text $1' >> "$2";;
  select) printf '%s\n' '---' 'template: missing' '---' 'input' > "$2";;
  model) printf '%s\n' '---' 'model: typo-provider/test' '---' 'edited' > "$2";;
  clear-model) printf '%s\n' 'edited' > "$2";;
  blank) : > "$2";;
  fail) exit 7;;
  INT|TERM|HUP)
    stty -echo
    (trap '' INT TERM HUP; echo ready > child-ready; exec sleep 15) &
    echo $! > child-pid
    while [ ! -f child-ready ]; do sleep 0.01; done
    kill -"$ACTION" "$PPID"
    wait;;
  fifo) rm "$2"; mkfifo "$2";;
  suspend) echo $$ > editor-pid; kill -TSTP 0; touch resumed; : > "$2";;
esac
"#;
