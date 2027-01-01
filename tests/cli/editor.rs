//! Exercise prompt composition with a real controlling terminal.
use std::{fs, path::Path, process::Command};

use super::pty::Pty;

impl Pty {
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
    fn assert_composition_blocked(&self, args: &str, shell_id: Option<&str>, diagnostic: &str) {
        let mut run = self.command(&format!(r#"exec "$LM_BIN" {args} >answer 2>diagnostic"#));
        if let Some(shell_id) = shell_id {
            run.env("LM_SHELL_ID", shell_id);
        }
        let output = run
            .env("EDITOR", "sh -c 'touch editor-started'")
            .output()
            .unwrap();
        let stderr = self.read("diagnostic");
        assert_eq!(output.status.code(), Some(1), "{args}: {stderr}");
        assert!(stderr.contains(diagnostic), "{args}: {stderr}");
        assert!(self.read("answer").is_empty());
        assert!(!self.root().join("editor-started").exists());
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
fn session_preflight_rejects_ineligible_composition_before_the_editor() {
    let Some(pty) = Pty::new() else { return };
    let root = pty.root();
    pty.assert_composition_blocked("--new", None, "no lm context found");
    pty.assert_composition_blocked("-a missing.pdf", None, "pass `--new` or `--detached`");
    assert!(!root.join(".lm").exists());

    let (log, original) = super::seed_status_session(root, &[]);
    let shell_id = super::SHELL.with(|shell| shell.id.clone());
    let integrated = Some(shell_id.as_str());
    pty.assert_composition_blocked("", None, "no current session");
    assert!(pty.read("diagnostic").contains("--session UUID"));
    pty.assert_composition_blocked("--edit seed", integrated, "no current session");
    assert!(pty.read("diagnostic").contains("lm switch UUID"));
    pty.assert_composition_blocked("--btw", integrated, "no current session");
    let missing = "00000000-0000-4000-8000-000000000002";
    pty.assert_composition_blocked(&format!("--session {missing}"), None, missing);

    super::select(root, super::STATUS_SESSION);
    fs::write(super::selection_file(), missing).unwrap();
    pty.assert_composition_blocked("", integrated, "stale session selection");
    fs::write(super::selection_file(), "not a UUID").unwrap();
    pty.assert_composition_blocked("", integrated, "invalid session selection");
    assert_eq!(fs::read_to_string(log).unwrap(), original);
    assert_eq!(root.join(".lm/sessions").read_dir().unwrap().count(), 1);
}

#[test]
fn composition_requires_initialized_storage_for_new_sessions() {
    let Some(pty) = Pty::new() else { return };
    let context = pty.root().join(".lm");
    fs::create_dir(&context).unwrap();
    fs::write(context.join("config.toml"), "# checked-in config\n").unwrap();

    for args in ["--new", "--detached"] {
        pty.assert_composition_blocked(args, None, "run `lm init`");
        assert!(pty.read("diagnostic").contains(".lm/sessions"));
    }
    assert_eq!(fs::read_dir(&context).unwrap().count(), 1);
    assert_eq!(pty.read(".lm/config.toml"), "# checked-in config\n");
}

#[test]
fn composition_rejects_missing_session_logs_before_the_editor() {
    let Some(pty) = Pty::new() else { return };
    let root = pty.root();
    let (log, _) = super::seed_selected_status_session(root, &[]);
    let shell_id = super::SHELL.with(|shell| shell.id.clone());
    fs::remove_file(&log).unwrap();

    pty.assert_composition_blocked(
        &format!("--session {}", super::STATUS_SESSION),
        None,
        "log.jsonl",
    );
    for args in ["", "--btw"] {
        pty.assert_composition_blocked(args, Some(&shell_id), "log.jsonl");
    }
    assert!(!log.exists());
    assert_eq!(
        fs::read_to_string(super::selection_file()).unwrap(),
        super::STATUS_SESSION
    );
}

#[test]
fn composition_rejects_invalid_session_headers_before_the_editor() {
    let Some(pty) = Pty::new() else { return };
    let (log, original) = super::seed_selected_status_session(pty.root(), &[]);
    let shell_id = super::SHELL.with(|shell| shell.id.clone());
    let explicit = format!("--session {}", super::STATUS_SESSION);
    let mut unsupported = super::session_header(super::STATUS_SESSION, "2026-01-01T00:00:00Z");
    unsupported["version"] = serde_json::json!(6);
    let wrong_id = super::session_header(
        "00000000-0000-4000-8000-000000000002",
        "2026-01-01T00:00:00Z",
    );
    for (header, expected) in [
        (super::jsonl(&[unsupported]), "unexpected header version"),
        (super::jsonl(&[wrong_id]), "does not match directory"),
        ("{invalid json}\n".into(), "header:"),
        (
            original.trim_end_matches('\n').to_owned(),
            "missing complete session header",
        ),
    ] {
        fs::write(&log, &header).unwrap();
        for (args, shell) in [
            (explicit.as_str(), None),
            ("", Some(shell_id.as_str())),
            ("--btw", Some(shell_id.as_str())),
        ] {
            pty.assert_composition_blocked(args, shell, expected);
            let stderr = pty.read("diagnostic");
            assert!(
                stderr.contains("unsupported format") && stderr.contains("log.jsonl"),
                "{stderr}"
            );
        }
        assert_eq!(fs::read_to_string(&log).unwrap(), header);
    }
}

#[test]
fn composition_checks_only_the_header_without_waiting_for_the_session_write_lock() {
    let Some(pty) = Pty::new() else { return };
    let (log, original) = super::seed_selected_status_session(pty.root(), &[]);
    let shell_id = super::SHELL.with(|shell| shell.id.clone());
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(log.with_file_name(".lock"))
        .unwrap();
    lock.lock().unwrap();
    // Preflight must not replay history; a bad record after the header is left for execution.
    let original = format!("{original}not a valid invocation record\n");
    fs::write(&log, &original).unwrap();

    for args in ["", "--btw"] {
        let output = pty
            .command(&format!(r#"exec "$LM_BIN" {args}"#))
            .env("LM_SHELL_ID", &shell_id)
            .env("EDITOR", "true")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("empty prompt"),
            "{output:?}"
        );
    }
    assert_eq!(fs::read_to_string(log).unwrap(), original);
}

#[test]
fn new_composition_rejects_a_malformed_shell_id_before_the_editor() {
    let Some(pty) = Pty::new() else { return };
    let root = pty.root();
    let shell_id = Some("not a UUID");
    let diagnostic = "LM_SHELL_ID must be a full hyphenated UUID";
    pty.assert_composition_blocked("--new", shell_id, "no lm context found");
    fs::write(root.join("note.pdf"), b"%PDF-1.0\n").unwrap();
    pty.assert_composition_blocked("--new --edit -a note.pdf seed", shell_id, diagnostic);
    assert!(!root.join(".lm").exists());

    let (log, original) = super::seed_status_session(root, &[]);
    pty.assert_composition_blocked("--new", shell_id, diagnostic);
    assert_eq!(root.join(".lm/sessions").read_dir().unwrap().count(), 1);
    assert_eq!(fs::read_to_string(log).unwrap(), original);
}

#[test]
fn new_and_explicit_session_modes_ignore_a_broken_selection_during_composition() {
    let Some(pty) = Pty::new() else { return };
    let (log, original) = super::seed_selected_status_session(pty.root(), &[]);
    fs::write(super::selection_file(), "not a UUID").unwrap();
    for args in [
        "--new".to_owned(),
        format!("--session {}", super::STATUS_SESSION),
        format!("--btw --session {}", super::STATUS_SESSION),
    ] {
        let output = super::SHELL.with(|shell| {
            pty.command(&format!(r#"exec "$LM_BIN" {args}"#))
                .env("LM_SHELL_ID", &shell.id)
                .env("EDITOR", "sh -c 'touch editor-started; : > \"$1\"' editor")
                .output()
                .unwrap()
        });
        let tty = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(1), "{args}: {tty}");
        assert!(tty.contains("empty prompt"), "{args}: {tty}");
        fs::remove_file(pty.root().join("editor-started")).unwrap();
    }
    assert_eq!(fs::read_to_string(log).unwrap(), original);
    assert_eq!(
        pty.root().join(".lm/sessions").read_dir().unwrap().count(),
        1
    );
    assert_eq!(
        fs::read_to_string(super::selection_file()).unwrap(),
        "not a UUID"
    );
}

#[test]
fn edited_prompt_uses_the_session_selected_after_composition() {
    let Some(pty) = Pty::new() else { return };
    let root = pty.root();
    let (log, original) = super::seed_selected_status_session(root, &[]);
    let next = super::seed_named_session(root, 2, "2026-01-02T00:00:00Z", None);
    fs::write(
        root.join("switch editor"),
        "set -eu\n\"$LM_BIN\" switch \"$NEXT\"\nprintf '\\nreselected prompt\\n' >> \"$1\"\n",
    )
    .unwrap();
    // Force a failure after recording the draft, without contacting a provider or starting a VM.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let output = super::SHELL.with(|shell| {
        pty.command(r#"exec "$LM_BIN" -m openai/test -L "$PORT" >answer"#)
            .env("LM_SHELL_ID", &shell.id)
            .env("NEXT", &next)
            .env("PORT", listener.local_addr().unwrap().port().to_string())
            .env("EDITOR", "sh './switch editor'")
            .output()
            .unwrap()
    });
    let tty = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{tty}");
    assert!(tty.contains("publish TCP port"), "{tty}");
    assert!(pty.read("answer").is_empty());
    assert_eq!(fs::read_to_string(log).unwrap(), original);
    assert!(
        pty.read(&format!(".lm/sessions/{next}/log.jsonl"))
            .contains("reselected prompt")
    );
    super::assert_selected(root, &next);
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

    let header = "---\n# Optional settings: template, model, effort, network, write, to-host, to-guest, mounts, secrets.\n";
    for (args, action, diagnostic, expected_seed) in [
        ("", "blank", "empty prompt", "---\n"),
        (
            "--new -a ignored.pdf -w -e high",
            "blank",
            "empty prompt",
            "effort: high\nwrite: true\n---\n",
        ),
        (
            "--detached -a ignored.pdf",
            "blank",
            "empty prompt",
            "---\n",
        ),
        (
            "--edit 'literal seed'",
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
        ("", "fail", "editor exited with status 7", "---\n"),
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
            "$LM_BIN" --edit seed | tee answer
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
        .command(r#"exec env --default-signal=CHLD --ignore-signal=CHLD "$LM_BIN" --edit seed"#)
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
    fs::create_dir_all(pty.root().join(".lm/sessions")).unwrap();
    let outside = tempfile::tempdir_in("/tmp").unwrap();
    let link = outside.path().join("linked-tmp");
    std::os::unix::fs::symlink(pty.root(), &link).unwrap();
    let output = pty
        .command(r#"exec "$LM_BIN" --new --edit seed"#)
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
    // Hold the project lock to signal lm after draft cleanup but before session creation.
    fs::create_dir_all(pty.root().join(".lm/sessions")).unwrap();
    let lock = fs::File::create(pty.root().join(".lm/.lock")).unwrap();
    lock.lock().unwrap();
    let output = pty
        .command(
            r#"
        env --default-signal=TERM "$LM_BIN" --new --edit -m openai/test seed </dev/null & p=$!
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
  settings-only) printf '%s\n' '---' 'model: openai/override' '---' > "$2";;
  rewrite) printf "%s\n" "---" "model: openai/current" "---" > "$2"; printf replacement >> "$2";;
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

impl Pty {
    fn fork_edit(&self, args: &str, action: &str) -> std::process::Output {
        self.mock_editor(
            &format!(r#"stty -g >original-tty; exec "$LM_BIN" fork {args} --edit >answer"#),
            action,
        )
        .env("LM_SHELL_ID", super::SHELL.with(|shell| shell.id.clone()))
        // Fail deterministically after prompt acceptance, before booting a VM.
        .env("MSB_HOME", self.root().join("msb"))
        .output()
        .unwrap()
    }
}

#[test]
fn fork_edit_seeds_and_submits_unchanged_prompts() {
    let Some(pty) = Pty::new() else { return };
    let root = pty.root();
    let (log, original) = super::seed_status_session(root, super::FORK_TURNS);
    fs::create_dir_all(root.join(".config/lm")).unwrap();
    fs::write(
        root.join(".config/lm/config.toml"),
        "model = \"openai/current\"\n",
    )
    .unwrap();
    for (args, first, last) in [
        ("4 --from 2", 2, 4),
        ("-1", 1, 4),
        ("3 --from 3", 3, 3),
        ("1", 1, 1),
        ("", 1, 5),
    ] {
        super::select(root, super::STATUS_SESSION);
        let output = pty.fork_edit(args, "unchanged");
        let tty = String::from_utf8_lossy(&output.stdout);
        assert!(
            tty.contains("workspace overlaps private Microsandbox storage"),
            "{args}: {tty}"
        );
        assert!(pty.read("seed").ends_with(super::FORK_TURNS[last - 1].0));
        pty.assert_draft_removed();
        let id = fs::read_to_string(super::selection_file()).unwrap();
        assert_ne!(id, super::STATUS_SESSION);
        let records = super::fork_records(root, &id);
        assert_eq!(records.len(), 1 + 2 * (last - first + 1));
        for (i, (prompt, _)) in super::FORK_TURNS[first - 1..last].iter().enumerate() {
            assert_eq!(records[1 + 2 * i]["prompt"], *prompt);
        }
        assert_eq!(records[records.len() - 2]["model"], "current");
        assert_eq!(records.last().unwrap()["status"], "failed");
    }
    assert_eq!(fs::read_to_string(log).unwrap(), original);
}

#[test]
fn fork_edit_reuses_verified_attachments_after_original_file_is_removed() {
    let Some(pty) = Pty::new() else { return };
    let root = pty.root();
    fs::write(root.join("note.pdf"), b"%PDF-1.0\n").unwrap();
    let output = super::integrated_lm(root, root)
        .env("MSB_HOME", root.join("msb"))
        .args(["--new", "-m", "openai/test", "-a", "note.pdf", ""])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("workspace overlaps"),
        "{output:?}"
    );
    fs::remove_file(root.join("note.pdf")).unwrap();
    let source = fs::read_to_string(super::selection_file()).unwrap();
    let original = super::fork_records(root, &source);
    fs::create_dir_all(root.join(".config/lm")).unwrap();
    fs::write(
        root.join(".config/lm/config.toml"),
        "model = \"openai/current\"\n",
    )
    .unwrap();
    let cancelled = pty.fork_edit("", "blank");
    assert!(String::from_utf8_lossy(&cancelled.stdout).contains("empty prompt"));
    super::assert_selected(root, &source);
    let unchanged = pty.fork_edit("", "unchanged");
    let fork = fs::read_to_string(super::selection_file()).unwrap();
    assert_ne!(fork, source, "{unchanged:?}");
    let records = super::fork_records(root, &fork);
    assert_eq!(records[1]["prompt"], "");
    assert_eq!(records[1]["attachments"], original[1]["attachments"]);

    let output = pty.fork_edit(&format!("--session {source}"), "settings-only");
    let edited = fs::read_to_string(super::selection_file()).unwrap();
    assert_ne!(edited, fork, "{output:?}");
    let records = super::fork_records(root, &edited);
    assert_eq!(records[1]["model"], "override");
    assert_eq!(records[1]["prompt"], "");
    assert_eq!(records[1]["attachments"], original[1]["attachments"]);

    let output = pty.fork_edit("", "rewrite");
    let id = fs::read_to_string(super::selection_file()).unwrap();
    assert_ne!(edited, id, "{output:?}");
    let records = super::fork_records(root, &id);
    assert_eq!(records[1]["prompt"], "replacement");
    assert_eq!(records[1]["attachments"], original[1]["attachments"]);
    assert_eq!(records[1]["attachments"].as_array().unwrap().len(), 1);
    let path = records[1]["attachments"][0]["path"].as_str().unwrap();
    fs::write(root.join(".lm").join(path), "bad").unwrap();
    fs::remove_file(root.join("seed")).unwrap();
    assert!(!pty.fork_edit("", "rewrite").status.success());
    assert!(!root.join("seed").exists());
    assert_eq!(fs::read_to_string(super::selection_file()).unwrap(), id);
}

#[test]
fn fork_edit_cancellation_and_preflight_errors_leave_selection_and_store_intact() {
    let Some(pty) = Pty::new() else { return };
    let root = pty.root();
    let (log, original) = super::seed_selected_status_session(root, super::FORK_TURNS);
    pty.assert_composition_blocked(
        "fork 1 --from 2 --edit",
        Some(&super::SHELL.with(|s| s.id.clone())),
        "start turn",
    );
    for action in ["blank", "fail", "INT", "model", "unchanged"] {
        let output = pty.fork_edit("", action);
        assert_eq!(
            output.status.code(),
            Some(if action == "INT" { 130 } else { 1 }),
            "{output:?}"
        );
        pty.assert_draft_removed();
        super::assert_selected(root, super::STATUS_SESSION);
        assert_eq!(root.join(".lm/sessions").read_dir().unwrap().count(), 1);
        assert_eq!(fs::read_to_string(&log).unwrap(), original);
    }
}
