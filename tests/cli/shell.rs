//! Run the installed-style wrappers in fresh shells, without credentials or a VM.
use std::{fs, path::Path, process::Command};

use super::{STATUS_SESSION, lm, seed_named_session, seed_status_session};

#[test]
fn shell_id_is_fresh_and_needs_no_context_or_configuration() {
    let temp = tempfile::tempdir().unwrap();
    let generate = || {
        let output = lm(temp.path(), temp.path())
            .env_remove("HOME")
            .env("LM_SHELL_ID", "invalid")
            .args(["shell", "id"])
            .output()
            .unwrap();
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{output:?}"
        );
        let line = String::from_utf8(output.stdout).unwrap();
        lm_state::session::parse_id(line.strip_suffix('\n').unwrap()).unwrap()
    };
    assert_ne!(generate(), generate());
    assert!(!temp.path().join(".lm").exists());
}

fn shell_available(shell: &str, required: &str) -> bool {
    match Command::new(shell).arg("--version").output() {
        Ok(output) if output.status.success() => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            assert!(std::env::var_os(required).is_none(), "{shell} is required");
            eprintln!("Shell integration test skipped: {shell} is not installed");
            false
        }
        result => panic!("could not check {shell} version: {result:?}"),
    }
}

fn wrapper(shell: &str, workspace: &Path) -> Command {
    let (target, flags): (_, &[_]) = match shell {
        "bash" => ("bash", &["--noprofile", "--norc"]),
        "fish" => ("fish", &["--no-config"]),
        "nu" => ("nushell", &["--no-config-file"]),
        "zsh" => ("zsh", &["-f"]),
        _ => unreachable!(),
    };
    let script = lm(workspace, workspace)
        .env("LM_SHELL_ID", "malformed")
        .args(["shell", "init", target])
        .output()
        .unwrap();
    assert!(
        script.status.success() && script.stderr.is_empty(),
        "{script:?}"
    );
    fs::write(workspace.join(format!("lm.{shell}")), script.stdout).unwrap();
    let mut command = Command::new(shell);
    command.args(flags);
    let binary = assert_cmd::cargo::cargo_bin!("lm");
    let path = std::env::join_paths(
        [binary.parent().unwrap().to_path_buf()]
            .into_iter()
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    command
        .current_dir(workspace)
        .env("PATH", path)
        .env("HOME", workspace)
        .env("TMPDIR", "/tmp")
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("BASH_ENV")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("ZDOTDIR")
        .env_remove("_lm_shell_id")
        .env_remove("LM_SHELL_ID");
    command
}

fn switch_in_shell(shell: &str, script: &str) {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let workspace = temp.path().join("spaces:$(false)\nand a newline");
    fs::create_dir(&workspace).unwrap();
    seed_status_session(&workspace, &[("first session", "saved")]);
    let second = seed_named_session(&workspace, 2, "2026-01-02T00:00:00Z", None);
    let nested = workspace.join("other project");
    fs::create_dir(&nested).unwrap();
    seed_status_session(&nested, &[]);

    let mut command = wrapper(shell, &workspace);
    let output = command
        .args(["-c", script])
        .env("FIRST", STATUS_SESSION)
        .env("SECOND", &second)
        .output()
        .unwrap();
    assert!(output.status.success(), "{shell}: {output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("first session"), "{stdout}");
    assert!(stdout.contains("Session: none"), "{stdout}");
    assert!(stdout.contains(&format!("* {second}")), "{stdout}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains(".lm/sessions/00000000-0000-0000-0000-000000000003")
    );
    assert!(!workspace.join(".lm/current").exists());
}

fn switch_in_bash_or_zsh(shell: &str) {
    switch_in_shell(
        shell,
        &format!(
            r#"
        set -eu
        init=$(command lm shell init {shell})
        eval "$init"
        lm switch "$FIRST" | cat
        source ./lm.{shell}
        if lm switch 00000000-0000-0000-0000-000000000003; then exit 5; fi
        lm history
        cd 'other project'
        lm history
        lm switch "$FIRST"
        cd ..
        [[ $(lm history) == *"first session"* ]]
        result=$(lm switch "$SECOND")
        lm sessions | cat
    "#
        ),
    );
}

#[test]
fn bash_switch_updates_only_the_calling_shell() {
    switch_in_bash_or_zsh("bash");
}

#[test]
fn zsh_switch_updates_only_the_calling_shell() {
    if shell_available("zsh", "LM_TEST_REQUIRE_ZSH") {
        switch_in_bash_or_zsh("zsh");
    }
}

#[test]
fn fish_switch_updates_only_the_calling_shell() {
    if !shell_available("fish", "LM_TEST_REQUIRE_FISH") {
        return;
    }
    switch_in_shell(
        "fish",
        r#"
        command lm shell init fish | source; or exit 1
        lm switch "$FIRST" | cat
        source ./lm.fish; or exit 2
        if lm switch 00000000-0000-0000-0000-000000000003; exit 5; end
        lm history; or exit 6
        cd 'other project'; or exit 7
        lm history; or exit 8
        lm switch "$FIRST"; or exit 9
        cd ..; or exit 10
        set -l history_lines (lm history); or exit 11
        string match -q '*first session*' -- $history_lines; or exit 12
        set -l result (lm switch "$SECOND"); or exit 13
        lm sessions | cat
    "#,
    );
}

#[test]
fn nushell_switch_uses_a_stable_identity() {
    if !shell_available("nu", "LM_TEST_REQUIRE_NU") {
        return;
    }
    switch_in_shell(
        "nu",
        r#"
        source ./lm.nu
        lm switch $env.FIRST
        let failed = (try { lm switch 00000000-0000-0000-0000-000000000003; false } catch { true })
        if not $failed { exit 5 }
        lm history
        cd 'other project'
        lm history
        lm switch $env.FIRST
        cd ..
        lm switch $env.SECOND
        lm sessions
    "#,
    );
}

#[test]
fn bash_selects_only_after_preflight_and_before_sandbox_failure() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let workspace = temp.path();
    seed_status_session(workspace, &[("previous session", "saved")]);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let output = wrapper("bash", workspace)
        .env("PORT", listener.local_addr().unwrap().port().to_string())
        .env("FIRST", STATUS_SESSION)
        .args([
            "-c",
            r#"
            set -eu
            source ./lm.bash
            source ./lm.bash
            lm switch "$FIRST"
            if lm --new -m unknown-provider/test 'not recorded'; then exit 3; fi
            if lm --new -m openai/test -a missing.pdf 'not recorded'; then exit 4; fi
            lm history
            lm --new -m openai/test -L "$PORT" -- 'recorded on retry' | cat
            lm history --full
        "#,
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("previous session"), "{stdout}");
    assert!(stdout.contains("recorded on retry"), "{stdout}");
    assert_eq!(
        fs::read_dir(workspace.join(".lm/sessions"))
            .unwrap()
            .count(),
        2
    );
}

#[test]
fn explicit_new_sessions_are_independent_across_bash_shells_and_unwrapped_calls() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let workspace = temp.path();
    let init = lm(workspace, workspace).arg("init").output().unwrap();
    assert!(init.status.success(), "{init:?}");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let mut shell = wrapper("bash", workspace);
    shell
        .args([
            "-c",
            r#"
        set -eu
        source ./lm.bash
        status=0
        lm --new -m openai/test -L "$PORT" "$PROMPT" || status=$?
        [[ $status == 1 ]]
        printf '%s\n' "$_lm_shell_id"
        "#,
        ])
        .env("PORT", &port)
        .stdout(std::process::Stdio::piped());
    let left = shell.env("PROMPT", "shell A").spawn().unwrap();
    let right = shell.env("PROMPT", "shell B").spawn().unwrap();
    let mut identities = Vec::new();
    for (child, prompt) in [(left, "shell A"), (right, "shell B")] {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let identity = String::from_utf8(output.stdout)
            .unwrap()
            .trim_end()
            .to_owned();
        let history = lm(workspace, workspace)
            .env("LM_SHELL_ID", &identity)
            .arg("history")
            .output()
            .unwrap();
        assert!(history.status.success(), "{history:?}");
        assert!(
            String::from_utf8_lossy(&history.stdout).contains(prompt),
            "{history:?}"
        );
        identities.push(identity);
    }
    assert_ne!(identities[0], identities[1]);
    for prompt in ["unwrapped A", "unwrapped B"] {
        let output = lm(workspace, workspace)
            .args(["--new", "-m", "openai/test", "-L", &port, prompt])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("publish TCP port"),
            "{output:?}"
        );
    }
    assert_eq!(
        fs::read_dir(workspace.join(".lm/sessions"))
            .unwrap()
            .count(),
        4
    );
    assert!(!workspace.join(".lm/current").exists());
}
