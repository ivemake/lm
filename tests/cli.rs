use std::{path::Path, process::Command};

// Keep a unique shell identity per test; never remove the shared runtime root.
struct TestShell {
    id: String,
}

impl TestShell {
    fn dir(&self) -> std::path::PathBuf {
        let uid = rustix::process::geteuid().as_raw();
        Path::new("/tmp")
            .join(format!("lm-{uid}/shells"))
            .join(&self.id)
    }
}

impl Drop for TestShell {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.dir());
    }
}

thread_local! {
    static SHELL: TestShell = TestShell { id: uuid::Uuid::new_v4().to_string() };
}

fn lm(cwd: &Path, home: &Path) -> Command {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("lm"));
    command
        .current_dir(cwd)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("OPENAI_API_KEY")
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("LM_SHELL_ID");
    command
}

const STATUS_SESSION: &str = "00000000-0000-4000-8000-000000000001";

fn integrated_lm(cwd: &Path, home: &Path) -> Command {
    let mut command = lm(cwd, home);
    SHELL.with(|shell| {
        command.env("LM_SHELL_ID", &shell.id);
    });
    command
}

fn switch(cwd: &Path, id: &str) -> std::process::Output {
    let output = integrated_lm(cwd, cwd)
        .args(["switch", id])
        .output()
        .unwrap();
    assert!(output.stdout.is_empty());
    output
}

#[track_caller]
fn select(cwd: &Path, id: &str) {
    let output = switch(cwd, id);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stderr, format!("Switched to {id}\n").as_bytes());
}

#[track_caller]
fn assert_selected(cwd: &Path, id: &str) {
    let output = integrated_lm(cwd, cwd).arg("history").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).starts_with(&format!("Session: {id}\n")),
        "{output:?}"
    );
}

#[test]
fn global_status_needs_no_context_or_credentials() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let output = lm(temp.path(), temp.path())
        .arg("history")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Session: none\nModel: not configured\nContext: none\n"
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn global_config_ignores_local_context_state() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::write(temp.path().join(".lm"), "not a context").unwrap();
    let output = lm(temp.path(), temp.path())
        .args(["config", "--global", "set", "model", "openai/global-model"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn prompt_without_model_fails_with_empty_stdout() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let output = lm(temp.path(), temp.path()).arg("hello").output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("no model configured")
    );
}

#[test]
fn invalid_attachment_fails_before_model_setup_or_implicit_context_creation() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let path = temp.path().join("notes.txt");
    std::fs::write(&path, "contents").unwrap();
    let output = lm(temp.path(), temp.path())
        .args(["--attach", "notes.txt", "review it"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("unsupported attachment extension")
    );
    assert!(!temp.path().join(".lm").exists());
}

#[test]
fn unknown_provider_fails_before_attachments_mounts_or_implicit_init() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let run = |args: &[&str]| lm(temp.path(), temp.path()).args(args).output().unwrap();
    assert!(
        run(&["config", "--global", "set", "model", "typo-provider/test"])
            .status
            .success()
    );
    std::fs::write(temp.path().join("note.pdf"), "%PDF-1.0\n").unwrap();
    for args in [
        &["--attach", "missing.pdf", "prompt"][..],
        &["--mount", "./missing:/input", "prompt"],
        &["--attach", "note.pdf", "prompt"],
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("unknown model provider \"typo-provider\""),
            "{stderr}"
        );
        assert!(!temp.path().join(".lm").exists());
    }
    // A valid override bypasses the configured typo, without changing config.
    let output = run(&["-m", "anthropic/test", "--attach", "notes.txt", "prompt"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unsupported attachment extension"),
        "{stderr}"
    );
    assert_eq!(
        run(&["config", "get", "model"]).stdout,
        b"typo-provider/test\n"
    );
}

#[test]
fn invalid_model_reference_does_not_create_or_switch_the_current_session() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let (log, contents) = seed_selected_status_session(temp.path(), &[]);
    for (model, expected) in [
        ("typo-provider/test", "unknown model provider"),
        (
            "anthropic/openai:claude-opus-5-5",
            "does not support request format",
        ),
    ] {
        let output = integrated_lm(temp.path(), temp.path())
            .args(["--new", "--model", model, "prompt"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{model}: {stderr}");
        assert_eq!(
            std::fs::read_dir(temp.path().join(".lm/sessions"))
                .unwrap()
                .count(),
            1
        );
        assert_selected(temp.path(), STATUS_SESSION);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), contents);
    }
}

#[test]
fn project_model_overrides_global_model() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let project = temp.path().join("project");
    std::fs::create_dir(&project).unwrap();

    assert!(
        lm(&project, temp.path())
            .args(["config", "--global", "set", "model", "openai/global-model",])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        lm(&project, temp.path())
            .arg("init")
            .status()
            .unwrap()
            .success()
    );
    assert!(
        lm(&project, temp.path())
            .args(["config", "set", "model", "codex/project-model"])
            .status()
            .unwrap()
            .success()
    );
    let output = lm(&project, temp.path())
        .args(["config", "get", "model"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "codex/project-model\n"
    );

    let status = lm(&project, temp.path()).arg("history").output().unwrap();
    assert!(status.status.success());
    assert_eq!(
        String::from_utf8(status.stdout).unwrap(),
        "Session: none\nModel: codex/project-model\n"
    );

    let stored = std::fs::read_to_string(project.join(".lm/config.local.toml")).unwrap();
    assert_eq!(stored, "model = \"codex/project-model\"\n");
    assert!(!stored.contains("provider"));
    assert_eq!(
        std::fs::read_to_string(project.join(".lm/config.toml")).unwrap(),
        ""
    );
}

#[test]
fn project_writes_preserve_the_other_configuration_file() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    assert!(
        lm(temp.path(), temp.path())
            .arg("init")
            .status()
            .unwrap()
            .success()
    );
    let shared = temp.path().join(".lm/config.toml");
    let local = temp.path().join(".lm/config.local.toml");
    std::fs::write(&shared, "# shared settings\n[sandbox]\nvcpus = 2\n").unwrap();
    let original = std::fs::read(&shared).unwrap();
    assert!(
        lm(temp.path(), temp.path())
            .args(["config", "set", "model", "codex/personal"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(std::fs::read(&shared).unwrap(), original);
    let original_local = std::fs::read(&local).unwrap();
    assert!(
        lm(temp.path(), temp.path())
            .args(["config", "set", "sandbox.memory_mib", "2048"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(std::fs::read(&local).unwrap(), original_local);
    assert!(!std::fs::read_to_string(&shared).unwrap().contains("model"));
    // Local model settings must not affect sandbox field resolution.
    let output = lm(temp.path(), temp.path())
        .args(["config", "get", "sandbox.vcpus"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"2\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(local).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn global_model_operations_ignore_invalid_project_files() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    assert!(
        lm(temp.path(), temp.path())
            .arg("init")
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(temp.path().join(".lm/config.toml"), "invalid toml [").unwrap();
    std::fs::write(temp.path().join(".lm/config.local.toml"), "invalid toml [").unwrap();
    assert!(
        lm(temp.path(), temp.path())
            .args(["config", "--global", "set", "model", "openai/global"])
            .status()
            .unwrap()
            .success()
    );
    let output = lm(temp.path(), temp.path())
        .args(["config", "--global", "get", "model"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"openai/global\n");
}

#[test]
fn project_model_in_shared_config_is_rejected() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    assert!(
        lm(temp.path(), temp.path())
            .arg("init")
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(
        temp.path().join(".lm/config.toml"),
        "model = \"openai/old\"\n",
    )
    .unwrap();
    let output = lm(temp.path(), temp.path())
        .args(["config", "get", "model"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("config.toml"), "{error}");
    assert!(error.contains("unknown field `model`"), "{error}");
    assert!(output.stdout.is_empty());
}

#[test]
fn sandbox_config_merges_project_fields_over_global_defaults() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let project = temp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    assert!(
        lm(&project, temp.path())
            .arg("init")
            .status()
            .unwrap()
            .success()
    );
    assert!(
        lm(&project, temp.path())
            .args([
                "config",
                "--global",
                "set",
                "sandbox.image",
                "custom-alpine",
            ])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        lm(&project, temp.path())
            .args([
                "config",
                "--global",
                "set",
                "sandbox.network_allowlist",
                r#"["global.example:443"]"#,
            ])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        lm(&project, temp.path())
            .args(["config", "set", "sandbox.vcpus", "2"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        lm(&project, temp.path())
            .args(["config", "set", "sandbox.network_allowlist", "[]"])
            .status()
            .unwrap()
            .success()
    );

    for (key, expected) in [
        ("sandbox.image", "custom-alpine\n"),
        ("sandbox.memory_mib", "1024\n"),
        ("sandbox.vcpus", "2\n"),
        ("sandbox.network_allowlist", "[]\n"),
    ] {
        let output = lm(&project, temp.path())
            .args(["config", "get", key])
            .output()
            .unwrap();
        assert!(output.status.success(), "get {key} failed");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
}

#[test]
fn sandbox_network_defaults_and_scope_overrides() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let run = |args: &[&str]| lm(temp.path(), temp.path()).args(args).output().unwrap();
    let key = "sandbox.network";
    assert!(run(&["init"]).status.success());
    assert_eq!(run(&["config", "get", key]).stdout, b"allowlist\n");
    assert!(
        run(&["config", "--global", "set", key, "public"])
            .status
            .success()
    );
    assert_eq!(run(&["config", "get", key]).stdout, b"public\n");
    assert!(run(&["config", "set", key, "none"]).status.success());
    assert!(!run(&["config", "set", key, "all"]).status.success());
    assert_eq!(run(&["config", "get", key]).stdout, b"none\n");
    assert_eq!(run(&["config", "--global", "get", key]).stdout, b"public\n");
    assert!(run(&["config", "set", key, "allowlist"]).status.success());
    assert_eq!(run(&["config", "get", key]).stdout, b"allowlist\n");
}

#[test]
fn model_input_limits_are_global_and_match_the_exact_model() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let run = |args: &[&str]| lm(temp.path(), temp.path()).args(args).output().unwrap();
    let key = "models.openrouter/org/model.1:free.max_input_tokens";
    assert!(run(&["init"]).status.success());
    assert!(!run(&["config", "set", key, "8000"]).status.success());
    assert!(
        run(&["config", "--global", "set", key, "8000"])
            .status
            .success()
    );
    for bad in ["0", "-1", "4294967296"] {
        assert!(
            !run(&["config", "--global", "set", key, bad])
                .status
                .success()
        );
    }
    assert_eq!(run(&["config", "get", key]).stdout, b"8000\n");
    assert_eq!(run(&["config", "--global", "get", key]).stdout, b"8000\n");
    assert!(
        !run(&[
            "config",
            "get",
            "models.openrouter/org/model.1.max_input_tokens"
        ])
        .status
        .success()
    );
}

#[test]
fn dns_nameservers_are_global_only_and_can_be_reset() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let run = |args: &[&str]| lm(temp.path(), temp.path()).args(args).output().unwrap();
    let key = "sandbox.dns_nameservers";
    let raw = r#"["127.0.0.1:5353","[::1]:5354"]"#;
    assert!(run(&["init"]).status.success());
    let output = run(&["config", "get", key]);
    assert!(output.status.success());
    assert_eq!(output.stdout, b"[]\n");
    let output = run(&["config", "--global", "get", key]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("is not set globally"));

    let project_path = temp.path().join(".lm/config.toml");
    let original_project = std::fs::read(&project_path).unwrap();
    let output = run(&["config", "set", key, raw]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--global"));
    assert_eq!(std::fs::read(&project_path).unwrap(), original_project);

    assert!(
        run(&["config", "--global", "set", key, raw])
            .status
            .success()
    );
    for args in [
        vec!["config", "--global", "get", key],
        vec!["config", "get", key],
    ] {
        let output = run(&args);
        assert!(output.status.success());
        assert_eq!(output.stdout, format!("{raw}\n").as_bytes());
    }

    for path in [project_path, temp.path().join(".lm/config.local.toml")] {
        std::fs::write(&path, "[sandbox]\ndns_nameservers = []\n").unwrap();
        let output = run(&["config", "get", key]);
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(path.to_str().unwrap()), "{error}");
        std::fs::write(path, "").unwrap();
    }

    assert!(
        run(&["config", "--global", "set", key, "[]"])
            .status
            .success()
    );
    let output = run(&["config", "get", key]);
    assert!(output.status.success());
    assert_eq!(output.stdout, b"[]\n");
}

#[test]
fn sandbox_image_conflicts_with_containerfile_in_the_same_scope() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let project = temp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    assert!(
        lm(&project, temp.path())
            .arg("init")
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(project.join(".lm/Containerfile"), "FROM alpine\n").unwrap();
    let config_path = project.join(".lm/config.toml");
    let original = std::fs::read(&config_path).unwrap();

    let output = lm(&project, temp.path())
        .args(["config", "set", "sandbox.image", "busybox"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("cannot both be specified")
    );
    assert_eq!(std::fs::read(config_path).unwrap(), original);

    let global_dir = temp.path().join(".config/lm");
    std::fs::create_dir_all(&global_dir).unwrap();
    std::fs::write(global_dir.join("Containerfile"), "FROM alpine\n").unwrap();
    let output = lm(&project, temp.path())
        .args(["config", "--global", "set", "sandbox.image", "busybox"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("cannot both be specified")
    );
}

#[test]
fn sandbox_enabled_is_not_a_configuration_key() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let output = lm(temp.path(), temp.path())
        .args(["config", "--global", "set", "sandbox.enabled", "false"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("unknown configuration key \"sandbox.enabled\"")
    );
}

#[test]
fn model_must_be_provider_qualified() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let output = lm(temp.path(), temp.path())
        .args(["config", "--global", "set", "model", "gpt-5.6"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("expected `<provider>/<model>`")
    );
}

#[test]
fn provider_is_not_a_configuration_key() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let output = lm(temp.path(), temp.path())
        .args(["config", "--global", "set", "provider", "openai"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("unknown configuration key \"provider\"; expected `model`")
    );
}

#[test]
fn nested_contexts_are_allowed_and_nearest_wins() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let nested = temp.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    assert!(
        lm(temp.path(), temp.path())
            .arg("init")
            .status()
            .unwrap()
            .success()
    );
    assert!(
        lm(&nested, temp.path())
            .arg("init")
            .status()
            .unwrap()
            .success()
    );
    assert!(nested.join(".lm").is_dir());
}

#[test]
fn prompt_and_subcommand_is_a_usage_error() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let status = lm(temp.path(), temp.path())
        .args(["hello", "init"])
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(2));
}

#[test]
fn duplicate_published_host_ports_fail_before_model_or_sandbox_start() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let output = lm(temp.path(), temp.path())
        .args(["-L", "8080:3000", "--local-forward", "8080:9000", "hello"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("host port 8080 is published more than once")
    );
}

#[test]
fn duplicate_remote_listeners_fail_before_model_or_sandbox_start() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let output = lm(temp.path(), temp.path())
        .args([
            "-R",
            "15432:5432",
            "--remote-forward",
            "15432:5433",
            "hello",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("guest port 15432 is forwarded more than once")
    );
}

fn jsonl(records: &[serde_json::Value]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}

fn session_header(id: &str, created: &str) -> serde_json::Value {
    serde_json::json!({"type": "session", "version": 8, "id": id, "created_at": created})
}

fn completed_invocation(
    id: usize,
    prompt: &str,
    response: &str,
    started: &str,
    completed: &str,
) -> [serde_json::Value; 2] {
    [
        serde_json::json!({"type": "invocation_started", "seq": 2 * id - 1,
            "invocation": id, "at": started, "provider": "openai", "model": "test-model", "prompt": prompt}),
        serde_json::json!({"type": "invocation_ended", "seq": 2 * id,
            "invocation": id, "at": completed, "status": "completed", "response": response}),
    ]
}

fn seed_status_session(root: &Path, turns: &[(&str, &str)]) -> (std::path::PathBuf, String) {
    let id = STATUS_SESSION;
    let dir = root.join(".lm/sessions").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let started = "2026-01-01T00:00:00Z";
    let mut records = vec![session_header(id, started)];
    for (index, (prompt, response)) in turns.iter().enumerate() {
        records.extend(completed_invocation(
            index + 1,
            prompt,
            response,
            started,
            "2026-01-01T00:00:01Z",
        ));
    }
    let log = jsonl(&records);
    let path = dir.join("log.jsonl");
    std::fs::write(&path, &log).unwrap();
    (path, log)
}

fn seed_selected_status_session(
    root: &Path,
    turns: &[(&str, &str)],
) -> (std::path::PathBuf, String) {
    let log = seed_status_session(root, turns);
    select(root, STATUS_SESSION);
    log
}

#[test]
fn a_blocked_history_writer_keeps_normal_termination_signals() {
    use rustix::process::{Pid, Signal, kill_process};
    use std::{io::Read, process::Stdio};

    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    seed_selected_status_session(tmp.path(), &[("question", &"x".repeat(2 * 1024 * 1024))]);
    for signal in [Signal::TERM, Signal::HUP] {
        // Match an ordinary child even when the suite runs under nohup.
        let normal = Command::new("sh")
            .args(["-c", &format!("kill -{} $$", signal.as_raw())])
            .status()
            .unwrap();
        let mut child = integrated_lm(tmp.path(), tmp.path())
            .args(["history", "--full"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Output has started, but the transcript cannot fit in the pipe.
        child.stdout.as_mut().unwrap().read_exact(&mut [0]).unwrap();
        kill_process(Pid::from_child(&child), signal).unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status, normal);
    }
}

#[test]
fn status_shows_numbered_history_without_credentials_or_log_changes() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let long_response = "x".repeat(150);
    let (path, original) = seed_selected_status_session(
        temp.path(),
        &[
            ("First\n prompt", "First\tresponse"),
            ("Second prompt", &long_response),
        ],
    );
    // Repeated reads keep the same IDs and do not rewrite the session log.
    for _ in 0..2 {
        let output = integrated_lm(temp.path(), temp.path())
            .arg("history")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "Session: 00000000-0000-4000-8000-000000000001\nModel: not configured\nStarted: 2026-01-01T00:00:00Z\n\n1  First prompt\n   ↳ First response\n\n2  Second prompt\n   ↳ {}...\n",
                "x".repeat(97)
            )
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
}

#[test]
fn status_of_empty_session_shows_only_metadata() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let (path, original) = seed_selected_status_session(temp.path(), &[]);
    let output = integrated_lm(temp.path(), temp.path())
        .arg("history")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Session: 00000000-0000-4000-8000-000000000001\nModel: not configured\nStarted: 2026-01-01T00:00:00Z\n"
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), original);
}

#[test]
fn history_matches_project_root_from_subdirectory() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let nested = temp.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let (path, original) = seed_selected_status_session(
        temp.path(),
        &[
            ("First\n prompt", "First\tresponse"),
            ("Second", &"x".repeat(150)),
        ],
    );
    let status = integrated_lm(temp.path(), temp.path())
        .arg("history")
        .output()
        .unwrap();
    assert!(status.status.success());
    for _ in 0..2 {
        let output = integrated_lm(&nested, temp.path())
            .arg("history")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout, status.stdout);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
}

#[test]
fn full_history_prints_only_complete_user_and_final_assistant_messages() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let prompt = format!("Review:\n\n```rust\n    {}\n```", "界".repeat(150));
    let response = format!("Final answer:\n\n  {}", "z".repeat(200));
    let (path, log) = seed_selected_status_session(temp.path(), &[(&prompt, &response), ("", "")]);
    // Keep provider history in the fixture to catch accidental raw-history rendering.
    let mut records = log
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    records.insert(2, serde_json::json!({
        "type": "checkpoint", "invocation": 1, "at": "2026-01-01T00:00:01Z",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "text", "text": "INTERMEDIATE_PROSE"},
                {"type": "toolcall", "id": {"provider": "call-1"}, "function": {
                    "name": "bash", "arguments": {"command": "TOOL_CALL_COMMAND"}
                }}
            ]},
            {"role": "user", "content": [
                {"type": "toolresult", "call": {"provider": "call-1"}, "name": "bash", "content": [
                    {"type": "text", "text": "TOOL_RESULT_TEXT"}
                ]}
            ]}
        ]
    }));
    for (seq, event) in records.iter_mut().enumerate().skip(1) {
        event["seq"] = seq.into();
    }
    let original = jsonl(&records);
    std::fs::write(&path, &original).unwrap();
    let expected = format!(
        "Session: 00000000-0000-4000-8000-000000000001\nModel: not configured\nStarted: 2026-01-01T00:00:00Z\n\n1  User:\n{prompt}\n\n   Assistant:\n{response}\n\n2  User:\n(empty)\n\n   Assistant:\n(empty)\n"
    );
    for flag in ["-f", "--full"] {
        let output = integrated_lm(temp.path(), temp.path())
            .args(["history", flag])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
    let compact = integrated_lm(temp.path(), temp.path())
        .arg("history")
        .output()
        .unwrap();
    assert!(compact.status.success());
    let compact = String::from_utf8(compact.stdout).unwrap();
    assert!(compact.contains("..."));
    for hidden in [
        "INTERMEDIATE_PROSE",
        "TOOL_CALL_COMMAND",
        "TOOL_RESULT_TEXT",
    ] {
        assert!(!compact.contains(hidden));
    }
    let events = integrated_lm(temp.path(), temp.path())
        .args(["show", "1", "--events"])
        .output()
        .unwrap();
    assert!(events.status.success(), "{events:?}");
    let events = String::from_utf8(events.stdout).unwrap();
    assert!(events.contains("Assistant:\nINTERMEDIATE_PROSE"));
    assert!(events.contains("Tool result for \"bash\" (call-1):\nTOOL_RESULT_TEXT"));
}

#[test]
fn full_history_matches_compact_metadata_for_absent_and_empty_sessions() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    // No context, initialized context without a session, and an empty session.
    for state in 0..3 {
        let stored = match state {
            1 => {
                let output = lm(temp.path(), temp.path()).arg("init").output().unwrap();
                assert!(output.status.success());
                None
            }
            2 => Some(seed_selected_status_session(temp.path(), &[])),
            _ => None,
        };
        let run = || integrated_lm(temp.path(), temp.path());
        let status = run().arg("history").output().unwrap();
        assert!(status.status.success());
        for args in [vec!["history", "-f"], vec!["history", "--full"]] {
            let output = run().args(args).output().unwrap();
            assert!(output.status.success());
            assert!(output.stderr.is_empty());
            assert_eq!(output.stdout, status.stdout);
        }
        if let Some((path, original)) = stored {
            assert_eq!(std::fs::read_to_string(path).unwrap(), original);
        } else {
            assert!(!temp.path().join(".lm/current").exists());
            if state == 0 {
                assert!(!temp.path().join(".lm").exists());
            }
        }
    }
}

#[test]
fn show_selects_full_turn_without_events_or_mutations() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let nested = temp.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let prompt = format!("Review:\n\n```rust\n    {}\n```\n", "界".repeat(150));
    let response = format!("Final answer:\n\n  {}", "z".repeat(200));
    let mut turns = vec![("other prompt", "other response"); 9];
    turns[0] = ("", "\x1b[31mred\x1b[0m\x07\r\n\ttext");
    turns.push((&prompt, &response));
    let (path, log) = seed_selected_status_session(temp.path(), &turns);
    let messages = serde_json::json!([
        {"role": "assistant", "content": [
            {"type": "text", "text": "INTERMEDIATE_PROSE"},
            {"type": "tool_call", "id": "call-1", "function": {
                "name": "bash", "arguments": {"command": "TOOL_CALL_COMMAND"}
            }}
        ]},
        {"role": "user", "content": [
            {"type": "tool_result", "id": "call-1", "content": [
                {"type": "text", "text": "TOOL_RESULT_TEXT"}
            ]}
        ]}
    ]);
    let original = log.replace("\"messages\":[]", &format!("\"messages\":{messages}"));
    std::fs::write(&path, &original).unwrap();
    // Showing saved text must not require even valid model configuration.
    std::fs::write(temp.path().join(".lm/config.toml"), "invalid toml [").unwrap();
    for (args, expected) in [
        (
            vec!["show"],
            format!("10  User:\n{prompt}\n    Assistant:\n{response}\n"),
        ),
        (
            vec!["show", "10"],
            format!("10  User:\n{prompt}\n    Assistant:\n{response}\n"),
        ),
        (
            vec!["show", "-1"],
            "9  User:\nother prompt\n\n   Assistant:\nother response\n".into(),
        ),
        (
            vec!["show", "1"],
            "1  User:\n(empty)\n\n   Assistant:\nred\n    text\n".into(),
        ),
    ] {
        let output = integrated_lm(&nested, temp.path())
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
        assert!(output.stderr.is_empty());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
    for turn in ["11", "-10", "-11"] {
        let output = integrated_lm(&nested, temp.path())
            .args(["show", turn])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains(&format!("turn {turn} not found"))
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn saved_transcripts_render_only_assistant_markdown_on_terminal_stdout() {
    if Command::new("script").arg("--version").output().is_err() {
        eprintln!("skipping PTY test: util-linux script is not installed");
        return;
    }
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let prompt = "# Literal **prompt**\n```";
    let response = "# Heading\n\n**answer**\x1b]0;UNSAFE\x07";
    seed_selected_status_session(temp.path(), &[("first", "**earlier**"), (prompt, response)]);
    for args in ["show", "show 2", "history --full"] {
        let output = Command::new("script")
            .args([
                "--quiet",
                "--return",
                "--command",
                &format!("stty rows 24 cols 80; exec \"$LM_TEST_BIN\" {args}"),
                "/dev/null",
            ])
            .env("LM_TEST_BIN", assert_cmd::cargo::cargo_bin!("lm"))
            .env("HOME", temp.path())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_RUNTIME_DIR")
            .env("LM_SHELL_ID", SHELL.with(|shell| shell.id.clone()))
            .current_dir(temp.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout)
            .unwrap()
            .replace("\r\n", "\n");
        assert!(
            text.contains(&format!("2  User:\n{prompt}\n\n   Assistant:\n")),
            "{text:?}"
        );
        assert!(text.contains("Heading") && text.contains("answer"));
        assert!(!text.contains("# Heading") && !text.contains("**answer**"));
        assert!(text.contains("\x1b[1m"), "expected bold styling: {text:?}");
        assert!(!text.contains("UNSAFE") && !text.contains("\x1b[?1049h"));
        assert_eq!(text.contains("Session:"), args.starts_with("history"));
        assert_eq!(text.contains("earlier"), args.starts_with("history"));
        assert!(!text.contains("**earlier**"));

        let piped = integrated_lm(temp.path(), temp.path())
            .args(args.split_whitespace())
            .output()
            .unwrap();
        assert!(piped.status.success());
        let text = String::from_utf8(piped.stdout).unwrap();
        assert!(text.ends_with(&format!(
            "2  User:\n{prompt}\n\n   Assistant:\n# Heading\n\n**answer**\n"
        )));
        assert!(!text.contains('\x1b'));
    }
}

#[test]
fn show_reports_absent_and_empty_sessions_without_creating_them() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    for (state, message) in [
        (0, "no lm context found"),
        (1, "no current session"),
        (2, "current session has no invocations"),
    ] {
        let stored = match state {
            1 => {
                assert!(
                    lm(temp.path(), temp.path())
                        .arg("init")
                        .output()
                        .unwrap()
                        .status
                        .success()
                );
                None
            }
            2 => Some(seed_selected_status_session(temp.path(), &[])),
            _ => None,
        };
        let run = || integrated_lm(temp.path(), temp.path());
        for args in [vec!["show"], vec!["show", "1"]] {
            let output = run().args(args).output().unwrap();
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty());
            assert!(String::from_utf8(output.stderr).unwrap().contains(message));
        }
        if let Some((path, original)) = stored {
            assert_eq!(std::fs::read_to_string(path).unwrap(), original);
        } else {
            assert!(!temp.path().join(".lm/current").exists());
            if state == 0 {
                assert!(!temp.path().join(".lm").exists());
            }
        }
    }
}

#[test]
fn history_and_show_include_interrupted_invocations_without_repairing_the_log() {
    let tmp = tempfile::tempdir().unwrap();
    let (path, mut contents) = seed_selected_status_session(tmp.path(), &[("Earlier", "Done")]);
    let at = "2026-01-01T00:00:02Z";
    contents.push_str(&jsonl(&[
        serde_json::json!({"type":"invocation_started", "seq":3, "invocation":2, "at":at,
            "prompt":"Edit the note", "provider":"mock", "model":"test"}),
        serde_json::json!({"type":"tool_intent", "seq":4, "invocation":2, "at":at,
            "dispatch_id":1, "step":1, "call_id":"a", "name":"bash", "args":{"command":"printf changed > note.txt"}}),
        serde_json::json!({"type":"tool_outcome", "seq":5, "invocation":2, "at":at,
            "dispatch_id":1, "outcome":"success"}),
        serde_json::json!({"type":"tool_intent", "seq":6, "invocation":2, "at":at,
            "dispatch_id":2, "step":1, "call_id":"b", "name":"bash", "args":{"command":"cargo test"}}),
    ]));
    contents.push_str("{\"torn");
    std::fs::write(&path, &contents).unwrap();
    for (args, expected) in [
        (vec!["history"], "2  Edit the note"),
        (vec!["history", "--full"], "Status: interrupted"),
        (vec!["show"], "2  User:\nEdit the note"),
        (
            vec!["show", "2", "--events"],
            "Tool \"bash\": outcome unknown",
        ),
    ] {
        let output = integrated_lm(tmp.path(), tmp.path())
            .args(&args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains(expected), "{stdout}");
        assert!(stdout.contains("interrupted; 1 tool succeeded; 1 tool with unknown outcome"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
    }
}

#[test]
fn show_retains_a_failed_prompt_under_its_original_number() {
    let tmp = tempfile::tempdir().unwrap();
    let (path, mut contents) = seed_selected_status_session(tmp.path(), &[("Earlier", "Done")]);
    let at = "2026-01-01T00:00:02Z";
    contents.push_str(&jsonl(&[
        serde_json::json!({"type":"invocation_started", "seq":3, "invocation":2, "at":at,
            "prompt":"Rejected input", "provider":"mock", "model":"test"}),
        serde_json::json!({"type":"invocation_ended", "seq":4, "invocation":2, "at":at,
            "status":"failed", "category":"model_or_agent"}),
    ]));
    contents.push_str(&jsonl(&completed_invocation(3, "Later", "Done", at, at)));
    std::fs::write(&path, &contents).unwrap();
    let output = integrated_lm(tmp.path(), tmp.path())
        .args(["show", "2"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("2  User:\nRejected input"));
    assert!(stdout.contains("Status: failed (model or agent)"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), contents);
}

#[test]
fn show_invalid_id_is_a_usage_error() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    // The parser unit test covers the invalid-ID matrix; check the process contract once.
    let output = lm(temp.path(), temp.path())
        .args(["show", "0"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
}

fn seed_named_session(root: &Path, number: u128, created: &str, updated: Option<&str>) -> String {
    let id = uuid::Uuid::from_u128(number).to_string();
    let dir = root.join(".lm/sessions").join(&id);
    std::fs::create_dir_all(&dir).unwrap();
    let mut records = vec![session_header(&id, created)];
    if let Some(updated) = updated {
        let prompt = format!("Prompt {number}\n\u{1b}[31msanitized\u{1b}[0m");
        records.extend(completed_invocation(1, &prompt, "answer", created, updated));
    }
    std::fs::write(dir.join("log.jsonl"), jsonl(&records)).unwrap();
    id
}

fn listed_ids(output: &str) -> Vec<&str> {
    output
        .lines()
        .filter_map(|line| {
            let id = line.get(2..38)?;
            uuid::Uuid::parse_str(id).ok().map(|_| id)
        })
        .collect()
}

#[test]
fn sessions_omits_unsupported_logs_without_changing_them_or_the_current_session() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let sessions = root.join(".lm/sessions");
    let created = "2026-01-01T00:00:00Z";
    let old = seed_named_session(root, 1, created, None);
    let old_path = sessions.join(&old).join("log.jsonl");
    let old_log = jsonl(&[
        serde_json::json!({"type":"session", "version":7, "id":&old, "created_at":created}),
        serde_json::json!({"type":"turn", "started_at":created, "completed_at":created,
            "provider":"openai", "model":"test", "prompt":"hello", "response":"done", "messages":[]}),
    ]);
    std::fs::write(&old_path, &old_log).unwrap();
    let corrupt = seed_named_session(root, 2, created, None);
    let corrupt_path = sessions.join(&corrupt).join("log.jsonl");
    let corrupt_log = format!("{}{{\n", jsonl(&[session_header(&corrupt, created)]));
    std::fs::write(&corrupt_path, &corrupt_log).unwrap();
    let good = seed_named_session(root, 3, created, None);
    let good_path = sessions.join(&good).join("log.jsonl");
    let good_log = std::fs::read(&good_path).unwrap();
    select(root, &good);
    let run = |args: &[&str]| integrated_lm(root, root).args(args).output().unwrap();
    let check_listing = |expected_ids: &[&str]| {
        let output = run(&["sessions"]);
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(listed_ids(&stdout), expected_ids);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(stderr.contains("skipped 2 session logs: unsupported format"));
        stdout
    };
    let check_rejection = |output: std::process::Output, path: &Path| {
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("unsupported format"), "{stderr}");
        let expected = path.canonicalize().unwrap();
        assert!(stderr.contains(expected.to_str().unwrap()), "{stderr}");
    };

    assert!(check_listing(&[&good]).contains(&format!("* {good}")));
    for (id, path) in [(&old, &old_path), (&corrupt, &corrupt_path)] {
        check_rejection(switch(root, id), path);
        assert_selected(root, &good);
    }
    assert_eq!(std::fs::read(&good_path).unwrap(), good_log);

    // A selected log can subsequently become unreadable.
    std::fs::write(&old_path, jsonl(&[session_header(&old, created)])).unwrap();
    select(root, &old);
    std::fs::write(&old_path, &old_log).unwrap();
    assert!(!check_listing(&[&good]).contains(&format!("* {good}")));
    for args in [
        &["history"][..],
        &["show"],
        &["--model", "openai/test", "resume"],
        &["--btw", "--model", "openai/test", "aside"],
    ] {
        check_rejection(run(args), &old_path);
    }

    std::fs::remove_dir_all(sessions.join(good)).unwrap();
    assert_eq!(check_listing(&[]), "No sessions found.\n");
    assert_eq!(std::fs::read_to_string(old_path).unwrap(), old_log);
    assert_eq!(std::fs::read_to_string(corrupt_path).unwrap(), corrupt_log);
}

#[test]
fn invalid_headers_are_omitted_from_listing_and_rejected_by_switch() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let created = "2026-01-01T00:00:00Z";
    let good = seed_named_session(root, 1, created, None);
    let bad = seed_named_session(root, 2, created, None);
    let path = root.join(".lm/sessions").join(&bad).join("log.jsonl");
    let mut cases = vec![
        (
            serde_json::json!(["session", 7, &bad, created]),
            "expected a JSON object",
        ),
        (
            serde_json::json!({"type":{"session":null},"version":8,"id":&bad,"created_at":created}),
            "expected a string",
        ),
    ];
    for (version, field, value, expected) in [
        (8, "type", None, "missing field `type`"),
        (
            8,
            "type",
            Some("invocation_started"),
            "expected type \"session\"",
        ),
        (8, "id", Some("wrong-id"), "does not match directory"),
        (8, "created_at", Some("not-a-date"), "invalid timestamp"),
        (5, "type", Some("session"), "unexpected header version"),
        (9, "type", Some("session"), "unexpected header version"),
    ] {
        let mut header = session_header(&bad, created);
        header["version"] = serde_json::json!(version);
        if let Some(value) = value {
            header[field] = serde_json::json!(value);
        } else {
            header.as_object_mut().unwrap().remove(field);
        }
        cases.push((header, expected));
    }
    select(root, &good);
    for (header, expected) in cases {
        let log = jsonl(&[header]);
        std::fs::write(&path, &log).unwrap();
        let output = integrated_lm(root, root).arg("sessions").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            listed_ids(&String::from_utf8(output.stdout).unwrap()),
            [&good]
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("skipped 1 session log: unsupported format")
        );
        let output = switch(root, &bad);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("unsupported format") && stderr.contains(expected),
            "{stderr}"
        );
        assert_selected(root, &good);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), log);
    }
}

#[test]
fn invalid_checkpoint_content_is_omitted_from_listing_and_rejected_by_show_and_switch() {
    let temp = tempfile::tempdir().unwrap();
    let (path, mut log) = seed_selected_status_session(temp.path(), &[]);
    let at = "2026-01-01T00:00:01Z";
    let [start, _] = completed_invocation(1, "hello", "done", at, at);
    log.push_str(&jsonl(&[
        start,
        serde_json::json!({
            "seq":2, "invocation":1, "at":at, "type":"checkpoint", "messages":[null],
        }),
    ]));
    std::fs::write(&path, &log).unwrap();
    let output = integrated_lm(temp.path(), temp.path())
        .args(["show", "--events"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("unsupported format") && stderr.contains("decode session message"),
        "{stderr}"
    );
    let expected = path.canonicalize().unwrap();
    assert!(stderr.contains(expected.to_str().unwrap()), "{stderr}");

    let good = seed_named_session(temp.path(), 2, at, None);
    select(temp.path(), &good);
    let output = integrated_lm(temp.path(), temp.path())
        .arg("sessions")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        listed_ids(&String::from_utf8(output.stdout).unwrap()),
        [&good]
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("skipped 1 session log: unsupported format"),
        "{stderr}"
    );

    let bad = path
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    let output = switch(temp.path(), bad);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("unsupported format") && stderr.contains("decode session message"),
        "{stderr}"
    );
    assert!(stderr.contains(expected.to_str().unwrap()), "{stderr}");
    assert_selected(temp.path(), &good);
    assert_eq!(std::fs::read_to_string(path).unwrap(), log);
}

#[test]
fn sessions_limits_order_and_footer_without_pager_or_configuration() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let base = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap();
    let mut ids = Vec::new();
    for number in 1..=137 {
        let created = (base + chrono::Duration::seconds(number)).to_rfc3339();
        ids.push(seed_named_session(
            temp.path(),
            number as u128,
            &created,
            None,
        ));
    }
    std::fs::write(temp.path().join(".lm/config.toml"), "invalid toml [").unwrap();
    let nested = temp.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    select(&nested, &ids[0]);
    for (args, count, hint) in [
        (vec!["sessions"], 20, true),
        (vec!["sessions", "--limit", "20"], 20, false),
        (vec!["sessions", "--limit", "1"], 1, false),
        (vec!["sessions", "--limit", "200"], 137, false),
        (vec!["sessions", "--all"], 137, false),
    ] {
        let output = integrated_lm(&nested, temp.path())
            .args(args)
            .env("PAGER", "/does/not/exist")
            .env("LESS", "invalid")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty());
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            listed_ids(&text),
            ids.iter()
                .rev()
                .take(count)
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
        assert!(text.contains("UPDATED"));
        assert!(!text.contains("CREATED"));
        assert!(text.contains(" ago"));
        assert_eq!(text.contains("Showing"), hint);
        if hint {
            assert!(
                text.ends_with(
                    "Showing 20 of 137 sessions. Use --limit N or --all to show more.\n"
                )
            );
        }
        if count == 137 {
            assert!(text.contains(&format!("* {}", ids[0])));
        }
    }
}

#[test]
fn sessions_sort_by_activity_and_switch_preserves_logs_and_order() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let old = seed_named_session(
        temp.path(),
        1,
        "2026-01-01T00:00:00Z",
        Some("2026-01-10T00:00:00Z"),
    );
    // Same update instant with a different offset; creation time breaks the tie.
    let tied = seed_named_session(
        temp.path(),
        2,
        "2026-01-02T00:00:00Z",
        Some("2026-01-09T19:00:00-05:00"),
    );
    let tied_id = seed_named_session(
        temp.path(),
        3,
        "2026-01-02T00:00:00Z",
        Some("2026-01-10T00:00:00Z"),
    );
    let empty = seed_named_session(temp.path(), 4, "2026-01-05T00:00:00Z", None);
    std::fs::write(temp.path().join(".lm/config.toml"), "invalid toml [").unwrap();
    let logs: Vec<_> = [&old, &tied, &tied_id, &empty]
        .into_iter()
        .map(|id| {
            let path = temp.path().join(".lm/sessions").join(id).join("log.jsonl");
            let original = std::fs::read(&path).unwrap();
            (path, original)
        })
        .collect();
    let nested = temp.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    for id in [&empty, &empty, &old] {
        select(&nested, id);
        let output = integrated_lm(&nested, temp.path())
            .arg("sessions")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            listed_ids(&text),
            vec![
                tied.as_str(),
                tied_id.as_str(),
                old.as_str(),
                empty.as_str()
            ]
        );
        assert!(text.contains(&format!("* {id}")));
        assert!(text.contains("(no invocations)"));
        assert!(text.contains("Prompt 1 sanitized"));
        assert!(!text.contains('\u{1b}'));
        assert!(!text.contains("Showing"));
        for (path, original) in &logs {
            assert_eq!(&std::fs::read(path).unwrap(), original);
        }
    }
    // No explicit ID: show must see the last successful switch.
    let output = integrated_lm(&nested, temp.path())
        .arg("show")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("Prompt 1")
    );
}

#[test]
fn sessions_empty_missing_context_and_invalid_arguments() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let id = "00000000-0000-4000-8000-000000000001";
    for args in [vec!["sessions"], vec!["switch"], vec!["switch", id]] {
        let output = lm(temp.path(), temp.path()).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("no lm context found")
        );
    }
    assert!(!temp.path().join(".lm").exists());
    assert!(
        lm(temp.path(), temp.path())
            .arg("init")
            .output()
            .unwrap()
            .status
            .success()
    );
    for args in [
        vec!["sessions"],
        vec!["sessions", "--all"],
        vec!["sessions", "--limit", "1"],
    ] {
        let output = lm(temp.path(), temp.path()).args(args).output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"No sessions found.\n");
        assert!(output.stderr.is_empty());
    }
    assert!(std::fs::symlink_metadata(temp.path().join(".lm/current")).is_err());
    for args in [
        vec!["sessions", "--limit", "0"],
        vec!["sessions", "--limit", "-1"],
        vec!["sessions", "--limit", "abc"],
        vec!["sessions", "--limit", "9999999999999999999999999"],
        vec!["sessions", "--all", "--limit", "1"],
        vec!["sessions", "--new"],
        vec!["sessions", "extra"],
        vec!["switch", "abc"],
        vec!["switch", "../outside"],
        vec!["switch", id, "extra"],
        vec!["switch", id, "--all"],
    ] {
        let output = lm(temp.path(), temp.path()).args(&args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn interactive_switch_requires_integration_and_terminal() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let root = temp.path();
    let id = seed_named_session(root, 1, "2026-01-01T00:00:00Z", None);
    select(root, &id);
    // Listing this entry would fail before the terminal diagnostic.
    std::fs::create_dir(
        root.join(".lm/sessions")
            .join(uuid::Uuid::new_v4().to_string()),
    )
    .unwrap();
    for (mut command, diagnostic) in [
        (lm(root, root), "requires shell integration"),
        (integrated_lm(root, root), "lm switch UUID"),
    ] {
        let output = command.arg("switch").output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(diagnostic));
        assert_selected(root, &id);
    }
}

#[test]
fn switch_failures_preserve_current_and_listing_reports_io_errors() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let good = seed_named_session(temp.path(), 1, "2026-01-01T00:00:00Z", None);
    let missing = uuid::Uuid::from_u128(2).to_string();
    let corrupt = seed_named_session(temp.path(), 3, "2026-01-01T00:00:00Z", None);
    let corrupt_log = temp
        .path()
        .join(".lm/sessions")
        .join(&corrupt)
        .join("log.jsonl");
    std::fs::write(&corrupt_log, "not json\n").unwrap();
    let linked = uuid::Uuid::from_u128(4).to_string();
    std::os::unix::fs::symlink(
        temp.path().join(".lm/sessions").join(&good),
        temp.path().join(".lm/sessions").join(&linked),
    )
    .unwrap();
    select(temp.path(), &good);
    for id in [&missing, &corrupt, &linked] {
        let output = switch(temp.path(), id);
        assert_selected(temp.path(), &good);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
    std::fs::remove_file(temp.path().join(".lm/sessions").join(&linked)).unwrap();
    std::fs::remove_file(&corrupt_log).unwrap();
    let output = lm(temp.path(), temp.path())
        .arg("sessions")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(&corrupt) && stderr.contains("open"),
        "{stderr}"
    );
    assert!(!stderr.contains("unsupported format"), "{stderr}");
    // A valid log with a mismatched header must not be selectable either.
    std::fs::copy(
        temp.path()
            .join(".lm/sessions")
            .join(&good)
            .join("log.jsonl"),
        &corrupt_log,
    )
    .unwrap();
    let output = switch(temp.path(), &corrupt);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("does not match directory")
    );
    assert_selected(temp.path(), &good);
}

fn write_skill(root: &Path, name: &str, yaml_description: &str) {
    let bundle = root.join(name);
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {yaml_description}\n---\nPrivate instructions.\n"),
    )
    .unwrap();
}

#[test]
fn skills_lists_the_effective_catalog_from_a_project_subdirectory() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let project = temp.path().join("project");
    let nested = project.join("src");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir(project.join(".lm")).unwrap();
    let xdg = temp.path().join("xdg");
    let global = xdg.join("lm/skills");
    write_skill(&global, "notes", "Global description");
    write_skill(&global, "audit-code", "Audit <title> tags");
    write_skill(
        &project.join(".agents/skills"),
        "notes",
        r#""Draft\n  \u001b[31mrelease\u001b[0m notes""#,
    );

    let output = lm(&nested, temp.path())
        .env("XDG_CONFIG_HOME", xdg)
        .arg("skills")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        output.stdout,
        b"NAME        DESCRIPTION\naudit-code  Audit <title> tags\nnotes       Draft release notes\n"
    );
    assert!(output.stderr.is_empty());
    assert_eq!(std::fs::read_dir(project.join(".lm")).unwrap().count(), 0);
}

#[test]
fn skills_without_a_context_lists_from_cwd_and_never_initializes_it() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let list = || lm(temp.path(), temp.path()).arg("skills").output().unwrap();
    let output = list();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"No skills found.\n");
    assert!(output.stderr.is_empty());

    let root = temp.path().join(".agents/skills");
    write_skill(&root, "ex", "Local example");
    let output = list();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"NAME  DESCRIPTION\nex    Local example\n");

    // A malformed winner fails the entire listing, even with another valid skill.
    let broken = root.join("other/SKILL.md");
    std::fs::create_dir(root.join("other")).unwrap();
    std::fs::write(&broken, "not a manifest").unwrap();
    let output = list();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains(broken.to_str().unwrap()));
    assert!(!temp.path().join(".lm").exists());
}

#[test]
fn skill_error_prints_a_sanitized_path() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let skill = temp.path().join(".agents/skills/bad\x1b[31mname");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "").unwrap();
    let output = lm(temp.path(), temp.path())
        .args(["--model", "openai/test", "hello"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains('\x1b'));
    assert!(
        stderr.contains("/badname: invalid skill directory name"),
        "{stderr}"
    );
}

#[test]
fn broken_skills_fail_prompts_before_session_setup_but_do_not_affect_status() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let project = temp.path().join("project");
    let nested = project.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    assert!(
        lm(&project, temp.path())
            .arg("init")
            .output()
            .unwrap()
            .status
            .success()
    );
    for root in [
        project.join(".agents/skills"),
        temp.path().join(".config/lm/skills"),
        temp.path().join("xdg/lm/skills"),
    ] {
        let demo = root.join("example");
        std::fs::create_dir_all(&demo).unwrap();
        let path = demo.join("SKILL.md");
        std::fs::write(&path, "not a skill").unwrap();
        let mut command = lm(&nested, temp.path());
        if root.starts_with(temp.path().join("xdg")) {
            command.env("XDG_CONFIG_HOME", temp.path().join("xdg"));
        }
        let output = command
            .args(["--model", "openai/test", "hello"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(path.to_str().unwrap()),
            "{output:?}"
        );
        assert!(!project.join(".lm/current").exists());
        assert!(
            lm(&nested, temp.path())
                .arg("history")
                .output()
                .unwrap()
                .status
                .success()
        );
        std::fs::remove_dir_all(demo).unwrap();
    }
    // One-shot prompts look only at their invocation directory, without creating a context.
    let outside = temp.path().join("one-shot");
    let demo = outside.join(".agents/skills/demo");
    std::fs::create_dir_all(&demo).unwrap();
    std::fs::write(demo.join("SKILL.md"), "not a skill").unwrap();
    let output = lm(&outside, temp.path())
        .args(["--model", "openai/test", "hello"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&output.stderr).contains("SKILL.md"));
    assert!(!outside.join(".lm").exists());
}

#[test]
fn init_completes_a_checked_out_template_context_without_overwriting_files() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let dir = temp.path().join(".lm");
    std::fs::create_dir_all(dir.join("templates")).unwrap();
    let tracked = [
        ("templates/review.md", "Review $1."),
        ("config.toml", "# shared config\n"),
        (".gitignore", "/sessions/\n# project rules\n"),
    ];
    for (name, text) in tracked {
        std::fs::write(dir.join(name), text).unwrap();
    }
    let run = |arg| lm(temp.path(), temp.path()).arg(arg).output().unwrap();
    assert!(run("init").status.success());
    assert_eq!(std::fs::read(dir.join("config.local.toml")).unwrap(), b"");
    std::fs::write(dir.join("config.local.toml"), "# personal settings\n").unwrap();
    assert!(run("init").status.success());
    for (name, text) in tracked {
        assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), text);
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("config.local.toml")).unwrap(),
        "# personal settings\n"
    );
    let sessions = run("sessions");
    assert!(sessions.status.success(), "{sessions:?}");
    assert_eq!(sessions.stdout, b"No sessions found.\n");
}

#[test]
fn blank_template_requires_an_attachment_before_starting_a_turn() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let run = |args: &[&str]| lm(temp.path(), temp.path()).args(args).output().unwrap();
    assert!(run(&["init"]).status.success());
    let dir = temp.path().join(".lm/templates");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("ask.md"), "---\ndescription: Ask\n---\n $1\n").unwrap();

    let blank = run(&["--new", "-m", "openai/test", "-t", "ask"]);
    assert_eq!(blank.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&blank.stderr).contains("expanded to a blank prompt"));
    assert!(std::fs::symlink_metadata(temp.path().join(".lm/current")).is_err());

    std::fs::write(temp.path().join("input.pdf"), b"%PDF-1.7").unwrap();
    for args in [&["-t", "ask", "-a", "input.pdf"][..], &[" "]] {
        assert!(String::from_utf8_lossy(&run(args).stderr).contains("no model configured"));
    }
}

#[test]
fn template_failure_precedes_attachment_and_session_setup() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let output = lm(temp.path(), temp.path())
        .args(["-a", "missing.pdf", "-t", "review", "stability"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("template \"review\" not found"));
    assert!(!temp.path().join(".lm").exists());
}

#[test]
fn template_cli_resolves_xdg_and_nearest_context_from_a_subdirectory() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let nested = temp.path().join("project/src");
    let local = temp.path().join("project/.lm/templates");
    let xdg = temp.path().join("xdg");
    let global = xdg.join("lm/templates");
    for dir in [&nested, &local, &global] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(global.join("review.md"), "Review $1.").unwrap();
    let run = || {
        lm(&nested, temp.path())
            .env("XDG_CONFIG_HOME", &xdg)
            .args(["-t", "review", "API stability"])
            .output()
            .unwrap()
    };
    assert!(String::from_utf8_lossy(&run().stderr).contains("no model configured"));
    std::fs::write(local.join("review.md"), "---\ndescription: unclosed").unwrap();
    let error = String::from_utf8(run().stderr).unwrap();
    assert!(
        error.contains("review.md") && error.contains("missing closing frontmatter"),
        "{error}"
    );
    assert!(!local.parent().unwrap().join("current").exists());
}

#[test]
fn templates_lists_only_effective_metadata_from_the_nearest_context() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let project = temp.path().join("project");
    let cwd = project.join("src");
    let local = project.join(".lm/templates");
    let outer = temp.path().join(".lm/templates");
    let xdg = temp.path().join("xdg");
    let global = xdg.join("lm/templates");
    for dir in [&cwd, &local, &outer, &global] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(outer.join("invisible.md"), "body").unwrap();
    std::fs::write(global.join("review.md"), [0xff]).unwrap(); // shadowed; never read
    std::fs::write(global.join("界.md.md"), "Private body $1").unwrap();
    std::fs::write(local.join(".md"), "not callable").unwrap();
    std::fs::write(local.join("notes.txt"), [0xff]).unwrap();
    let review = local.join("review.md");
    std::fs::write(&review, "---\nargument-hint: '[対象]'\ndescription: \"Review\\n \\u001b[31mstaged\\u001b[0m changes\"\nextra: {key: value}\n---\n$1").unwrap();
    std::fs::write(project.join(".lm/config.toml"), "[invalid toml").unwrap();
    let list = || {
        lm(&cwd, temp.path())
            .env("XDG_CONFIG_HOME", &xdg)
            .arg("templates")
            .output()
            .unwrap()
    };
    let output = list();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        concat!(
            "NAME    ARGUMENT HINT       DESCRIPTION\n",
            "review  [対象]              Review staged changes\n",
            "界.md   (no argument hint)  (no description)\n",
        )
    );
    std::fs::write(global.join("review.md"), "valid global fallback").unwrap();
    std::fs::write(&review, "---\ndescription: [invalid, type]\n---\nbody").unwrap();
    let output = list();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains(review.to_str().unwrap()));
    assert!(!project.join(".lm/sessions").exists());
    assert!(std::fs::symlink_metadata(project.join(".lm/current")).is_err());
}

#[test]
fn templates_outside_a_context_lists_global_or_empty_without_creating_state() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let run = |args: &[&str]| lm(temp.path(), temp.path()).args(args).output().unwrap();
    let output = run(&["templates"]);
    assert!(output.status.success());
    assert_eq!(output.stdout, b"No templates found.\n");
    assert!(output.stderr.is_empty());
    let global = temp.path().join(".config/lm/templates");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::write(global.join("ask.md"), "---\ndescription: ' '\n---\n$1").unwrap();
    let output = run(&["templates"]);
    assert!(output.status.success());
    assert_eq!(
        output.stdout,
        b"NAME  ARGUMENT HINT       DESCRIPTION\nask   (no argument hint)  (no description)\n"
    );
    let output = run(&["templates", "extra"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(!temp.path().join(".lm").exists());
}

#[cfg(target_os = "linux")]
#[path = "cli/pty.rs"]
mod pty;

#[cfg(target_os = "linux")]
#[path = "cli/editor.rs"]
mod editor;

#[test]
fn bind_mounts_resolve_relative_to_cwd_and_fail_before_session_setup() {
    use std::{
        fs,
        os::unix::{fs::symlink, net::UnixListener},
    };
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let cwd = tmp.path().join("child");
    fs::create_dir(&cwd).unwrap();
    assert!(
        lm(tmp.path(), tmp.path())
            .arg("init")
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::write(cwd.join("note"), "contents").unwrap();
    fs::create_dir(cwd.join("out")).unwrap();
    symlink(tmp.path().join(".lm"), cwd.join("alias")).unwrap();
    let _socket = UnixListener::bind(cwd.join("socket")).unwrap();

    for (specs, expected) in [
        (
            vec!["./note:/note:rw"],
            "regular files can only be mounted read-only",
        ),
        (vec!["./missing:/input"], "resolve host source"),
        (vec!["./socket:/socket"], "regular file or directory"),
        (vec!["./alias:/input"], "overlaps the workspace's .lm"),
        (vec!["..:/input"], "overlaps the workspace's .lm"),
        (vec!["/:/input"], "host filesystem root"),
        (vec!["./note:/workspace/note"], "reserved path /workspace"),
        (vec!["./note:/skills"], "reserved path /skills"),
        (vec!["./out:/.msb/file-mounts"], "reserved path /.msb"),
        (
            vec!["./out:/exports", "./note://exports/./"],
            "guest target overlaps /exports",
        ),
        (
            vec!["./note:/exports/file", "./out:/exports"],
            "guest target overlaps /exports/file",
        ),
    ] {
        let mut cmd = lm(&cwd, tmp.path());
        for spec in specs {
            cmd.args(["-v", spec]);
        }
        let output = cmd.args(["--new", "prompt"]).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains(expected),
            "{stderr}"
        );
        assert!(output.stdout.is_empty());
        assert!(!tmp.path().join(".lm/current").exists());
    }

    // Accepted without a model or VM: both paths exist relative to cwd only.
    let output = lm(&cwd, tmp.path())
        .args(["-v", "./note:/note", "--mount=./out:/output:rw", "prompt"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&output.stderr).contains("no model configured"));
    for subcommand in ["init", "history"] {
        let output = lm(&cwd, tmp.path())
            .args([subcommand, "-v", "./note:/note"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
    }
}

#[test]
fn attachment_does_not_create_context_when_bind_would_expose_it() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::write(temp.path().join("note.pdf"), "%PDF-1.0\n").unwrap();
    for flag in ["--new", "--detached"] {
        let output = lm(temp.path(), temp.path())
            .args([flag, "-a", "note.pdf", "-v", ".:/extra", "prompt"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("overlaps the workspace's .lm"), "{stderr}");
        assert!(!temp.path().join(".lm").exists());
    }
}

#[test]
fn attachments_outside_a_context_require_explicit_creation() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    for flag in ["--new", "--detached"] {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let root = temp.path();
        let pdf = b"%PDF-1.0\n";
        std::fs::write(root.join("note.pdf"), pdf).unwrap();
        let run = |args: &[&str]| {
            lm(root, root)
                .args(["-m", "openai/test", "-L", &port])
                .args(args)
                .output()
                .unwrap()
        };

        let one_shot = run(&["one shot"]);
        assert_eq!(one_shot.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&one_shot.stderr).contains("publish TCP port"));
        assert!(!root.join(".lm").exists());

        let blocked = run(&["-a", "note.pdf", "review it"]);
        assert_eq!(blocked.status.code(), Some(1));
        assert!(blocked.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&blocked.stderr);
        assert!(
            stderr.contains("no current session")
                && stderr.contains("--new")
                && stderr.contains("--detached"),
            "{blocked:?}"
        );
        assert!(!root.join(".lm").exists());

        let recorded = run(&[flag, "-a", "note.pdf", "review it"]);
        assert_eq!(recorded.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&recorded.stderr).contains("publish TCP port"),
            "{recorded:?}"
        );
        assert_eq!(root.join(".lm/sessions").read_dir().unwrap().count(), 1);
        let attachments = root.join(".lm/attachments");
        assert_eq!(attachments.read_dir().unwrap().count(), 1);
        let blob = attachments.read_dir().unwrap().next().unwrap().unwrap();
        assert_eq!(std::fs::read(blob.path()).unwrap(), pdf);
    }
}

#[test]
fn malformed_shell_id_does_not_initialize_context_for_new_prompt_with_attachment() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let root = temp.path();
    std::fs::write(root.join("note.pdf"), "%PDF-1.0\n").unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let run = |flag| {
        lm(root, root)
            .env("LM_SHELL_ID", "not a UUID")
            .args([
                flag,
                "-m",
                "openai/test",
                "-L",
                &port,
                "-a",
                "note.pdf",
                "review it",
            ])
            .output()
            .unwrap()
    };

    let output = run("--new");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("LM_SHELL_ID must be a full hyphenated UUID"),
        "{output:?}"
    );
    assert!(!root.join(".lm").exists());

    let detached = run("--detached");
    assert_eq!(detached.status.code(), Some(1), "{detached:?}");
    assert!(
        String::from_utf8_lossy(&detached.stderr).contains("publish TCP port"),
        "{detached:?}"
    );
    assert_eq!(root.join(".lm/sessions").read_dir().unwrap().count(), 1);
    assert_eq!(root.join(".lm/attachments").read_dir().unwrap().count(), 1);
}

#[test]
fn bind_mount_cannot_expose_forwarding_staging() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let output = lm(tmp.path(), tmp.path())
        .args(["-R5432", "-v", "/tmp:/host-temp", "prompt"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot stage reverse forwarding sockets"),
        "{stderr}"
    );
    assert!(!tmp.path().join(".lm").exists());
}

#[test]
fn workspace_and_extra_mounts_cannot_expose_shell_storage() {
    use std::os::unix::fs::PermissionsExt;

    // Establish a real selection without XDG, then check mounts from a different environment.
    let outside = tempfile::tempdir_in("/tmp").unwrap();
    seed_selected_status_session(outside.path(), &[]);
    let shell_dir = SHELL.with(TestShell::dir);
    let project = tempfile::tempdir_in(&shell_dir).unwrap();
    let workspace = project.path();
    let xdg = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let history = integrated_lm(outside.path(), outside.path())
        .env("XDG_RUNTIME_DIR", xdg.path())
        .arg("history")
        .output()
        .unwrap();
    assert!(history.status.success(), "{history:?}");
    assert!(String::from_utf8_lossy(&history.stdout).contains(STATUS_SESSION));
    let reject = |mut command: Command, args: &[&str]| {
        command.env("XDG_RUNTIME_DIR", xdg.path());
        let output = command
            .args(["-m", "openai/test"])
            .args(args)
            .arg("prompt")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("overlaps shell selection storage"),
            "{output:?}"
        );
    };
    reject(lm(Path::new("/tmp"), outside.path()), &["-w"]); // Ancestor of storage.
    reject(lm(workspace, workspace), &["-w"]); // Inside storage, without integration.
    assert!(!workspace.join(".lm").exists());
    let (log, contents) = seed_status_session(workspace, &[]);
    reject(lm(workspace, workspace), &[]);
    for args in [&["--detached"][..], &["--session", STATUS_SESSION]] {
        reject(integrated_lm(workspace, workspace), args);
    }
    assert_eq!(
        workspace.join(".lm/sessions").read_dir().unwrap().count(),
        1
    );
    assert_eq!(std::fs::read_to_string(log).unwrap(), contents);
    let mount = format!("{}:/data:rw", shell_dir.display());
    reject(lm(outside.path(), outside.path()), &["-v", &mount]);
}

#[test]
fn unrelated_prompt_does_not_require_a_private_xdg_runtime() {
    use std::os::unix::fs::PermissionsExt;

    let project = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    std::fs::set_permissions(xdg.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = lm(project.path(), project.path())
        .env("XDG_RUNTIME_DIR", xdg.path())
        .arg("prompt")
        .output()
        .unwrap();
    // Model validation follows mount preflight; no sandbox or credentials required.
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no model configured"),
        "{output:?}"
    );
    assert!(!xdg.path().join("lm").exists());
}

#[test]
fn unintegrated_show_and_aside_suggest_an_explicit_session() {
    let temp = tempfile::tempdir().unwrap();
    seed_status_session(temp.path(), &[]);
    for args in [&["show"][..], &["-m", "openai/test", "--btw", "aside"]] {
        let output = lm(temp.path(), temp.path()).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("--session UUID"),
            "{output:?}"
        );
    }
}

#[test]
fn selection_is_scoped_to_the_discovered_project_and_ignores_legacy_symlinks() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let root = temp.path();
    seed_status_session(root, &[("outer prompt", "done")]);
    let legacy = root.join(".lm/current");
    let target = format!("sessions/{STATUS_SESSION}");
    std::os::unix::fs::symlink(&target, &legacy).unwrap();
    let inner = root.join("inner");
    std::fs::create_dir(&inner).unwrap();
    // Use the same ID in both projects to detect resolution by UUID alone.
    seed_status_session(&inner, &[("inner prompt", "done")]);
    for (cwd, project, expected) in [
        (root, None, false),
        (&inner, Some(root), false),
        (root, Some(root), true),
        (&inner, Some(inner.as_path()), true),
    ] {
        if let Some(project) = project {
            select(project, STATUS_SESSION);
        }
        let output = integrated_lm(cwd, root).arg("history").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(stdout.contains(STATUS_SESSION), expected, "{stdout}");
        assert_eq!(stdout.contains("inner prompt"), expected && cwd == inner);
        assert_eq!(stdout.contains("outer prompt"), expected && cwd == root);
    }
    assert_eq!(std::fs::read_link(legacy).unwrap(), Path::new(&target));
    let output = lm(root, root)
        .args(["switch", STATUS_SESSION])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires shell integration"));
}

// Used only to inject broken selection storage after a real switch.
fn selection_file() -> std::path::PathBuf {
    SHELL.with(|shell| {
        shell
            .dir()
            .read_dir()
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_none())
            .unwrap()
    })
}

#[test]
fn publication_failure_settles_the_recorded_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    seed_selected_status_session(root, &[]);
    let path = selection_file();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap(); // Cannot replace a directory by rename.
    let output = integrated_lm(root, root)
        .args(["--new", "-m", "openai/test", "unpublished"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("replace"),
        "{output:?}"
    );
    let id = root
        .join(".lm/sessions")
        .read_dir()
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .find(|id| id != STATUS_SESSION)
        .unwrap();
    let history = lm(root, root)
        .args(["history", "--full", "--session"])
        .arg(id)
        .output()
        .unwrap();
    assert!(history.status.success(), "{history:?}");
    let text = String::from_utf8_lossy(&history.stdout);
    assert!(
        text.contains("unpublished") && text.contains("Status: failed (session selection)"),
        "{text}"
    );
}

#[test]
fn stale_or_malformed_selection_requires_explicit_recovery() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let root = temp.path();
    seed_status_session(root, &[]);
    let missing = seed_named_session(root, 2, "2026-01-02T00:00:00Z", None);
    select(root, &missing);
    std::fs::remove_dir_all(root.join(".lm/sessions").join(&missing)).unwrap();
    let command = || integrated_lm(root, root);
    for malformed in [false, true] {
        if malformed {
            std::fs::write(selection_file(), "not a UUID").unwrap();
        }
        for args in [&["history"][..], &["-m", "openai/test", "resume"]] {
            let output = command().args(args).output().unwrap();
            assert_eq!(output.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&output.stderr).contains("session selection"));
        }
        assert!(!root.join(".lm/sessions").join(&missing).exists());
        let list = command().arg("sessions").output().unwrap();
        assert!(list.status.success(), "{list:?}");
        assert!(!String::from_utf8_lossy(&list.stdout).contains('*'));
        select(root, STATUS_SESSION);
        let history = command().arg("history").output().unwrap();
        assert!(String::from_utf8_lossy(&history.stdout).contains(STATUS_SESSION));
    }
}

#[test]
fn plain_prompts_require_a_selection_even_when_sessions_exist() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let root = temp.path();
    let init = lm(root, root).arg("init").output().unwrap();
    assert!(init.status.success(), "{init:?}");
    std::fs::write(root.join("note.pdf"), b"%PDF-1.0\n").unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let spawn = |mut command: Command| {
        command
            .args([
                "-m",
                "openai/test",
                "-L",
                &port,
                "-a",
                "note.pdf",
                "review it",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let assert_blocked = |child: std::process::Child, integrated: bool| {
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("no current session") && stderr.contains("--new"),
            "{output:?}"
        );
        assert_eq!(stderr.contains("lm switch UUID"), integrated, "{output:?}");
        if !integrated {
            assert!(stderr.contains("--session UUID"), "{output:?}");
        }
    };

    // Neither of two concurrent plain prompts can bootstrap a selection.
    let left = spawn(integrated_lm(root, root));
    let right = spawn(integrated_lm(root, root));
    assert_blocked(left, true);
    assert_blocked(right, true);
    assert_blocked(spawn(lm(root, root)), false);
    assert_eq!(root.join(".lm/sessions").read_dir().unwrap().count(), 0);

    let (log, original) = seed_status_session(root, &[]);
    assert_blocked(spawn(integrated_lm(root, root)), true);
    assert_blocked(spawn(lm(root, root)), false);
    assert_eq!(root.join(".lm/sessions").read_dir().unwrap().count(), 1);
    assert_eq!(std::fs::read_to_string(log).unwrap(), original);
    assert!(!root.join(".lm/attachments").exists());
    let history = integrated_lm(root, root).arg("history").output().unwrap();
    assert!(history.status.success(), "{history:?}");
    assert!(
        history.stdout.starts_with(b"Session: none\n"),
        "{history:?}"
    );
}

#[test]
fn plain_prompts_share_the_selected_session_and_overrides_leave_it_selected() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let root = temp.path();
    seed_status_session(root, &[]);
    let selected = seed_named_session(root, 2, "2026-01-02T00:00:00Z", None);
    select(root, &selected);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let command = || integrated_lm(root, root);
    let prompt = |args: &[&str]| {
        command()
            .args(["-m", "openai/test", "-L", &port])
            .args(args)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let failed_after_start = |child: std::process::Child| {
        let output = child.wait_with_output().unwrap();
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("publish TCP port"),
            "{output:?}"
        );
    };
    for child in [prompt(&["left"]), prompt(&["right"])] {
        failed_after_start(child);
    }
    assert_eq!(root.join(".lm/sessions").read_dir().unwrap().count(), 2);
    failed_after_start(prompt(&["--session", STATUS_SESSION, "explicit"]));
    failed_after_start(prompt(&["--detached", "independent"]));
    failed_after_start(prompt(&["--btw", "aside"]));
    assert_selected(root, &selected);
    let history = command().args(["history", "--full"]).output().unwrap();
    let text = String::from_utf8_lossy(&history.stdout);
    assert!(text.contains("left") && text.contains("right"), "{text}");
    for other in ["explicit", "independent", "aside"] {
        assert!(!text.contains(other), "{text}");
    }
    let explicit = lm(root, root)
        .args(["history", "--session", STATUS_SESSION])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&explicit.stdout).contains("explicit"));
    assert_eq!(root.join(".lm/sessions").read_dir().unwrap().count(), 3);
}

#[path = "cli/shell.rs"]
mod shell;

#[test]
fn exec_preserves_error_status_when_stderr_pipe_is_closed() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = lm(dir.path(), dir.path())
        .args(["exec", "-R5432", "-R5432:1234", "--", "true"])
        .stderr(writer)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
}

#[test]
fn exec_validates_forwarding_without_creating_a_session() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let output = lm(dir.path(), dir.path())
        .args(["exec", "-R5432", "-R5432:1234", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("guest port 5432 is forwarded more than once")
    );
    assert!(!dir.path().join(".lm").exists());
}

#[test]
#[ignore = "requires microsandbox and hardware virtualization"]
fn real_microvm_exec_preserves_stdio_arguments_cwd_and_status() {
    use std::{io::Write, process::Stdio};
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join(".lm")).unwrap();
    std::fs::write(
        root.join(".lm/config.toml"),
        "[sandbox]\nimage = 'alpine'\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("nested")).unwrap();
    // Keep the SDK catalog in its protected home, outside the mounted workspace.
    let mut child = Command::new(assert_cmd::cargo::cargo_bin!("lm"))
        .current_dir(root.join("nested"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("LM_SHELL_ID")
        .args([
            "exec",
            "--",
            "sh",
            "-c",
            r#"printf '%s:%s:' "$PWD" "$1"; cat; printf err >&2; exit 42"#,
            "sh",
            "a b;$HOME",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"\0\xff").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(42), "{output:?}");
    assert_eq!(output.stdout, b"/workspace/nested:a b;$HOME:\0\xff");
    assert_eq!(output.stderr, b"err");
    assert_eq!(std::fs::read_dir(root.join(".lm")).unwrap().count(), 1);
}

#[path = "cli/secrets.rs"]
mod secrets;

const FORK_TURNS: &[(&str, &str)] = &[
    ("one", "1"),
    ("two", "2"),
    ("three", "3"),
    ("four", "4"),
    ("five", "5"),
];

fn fork_records(root: &Path, id: &str) -> Vec<serde_json::Value> {
    std::fs::read_to_string(root.join(".lm/sessions").join(id).join("log.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn fork_selects_and_prints_a_new_session_without_a_model() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (log, original) = seed_status_session(root, FORK_TURNS);
    for (args, first, last) in [
        ("fork", 1, 5),
        ("fork 3", 1, 3),
        ("fork 3 --from 2", 2, 3),
        ("fork -1", 1, 4),
        ("fork --from -2", 3, 5),
        ("fork -1 --from -2", 3, 4),
        ("fork 3 --from -2", 3, 3),
        ("fork -1 --from 2", 2, 4),
        ("fork 3 --from 3", 3, 3),
    ] {
        select(root, STATUS_SESSION);
        let output = integrated_lm(root, root)
            .args(args.split_whitespace())
            .output()
            .unwrap();
        assert!(output.status.success(), "{args}: {output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let id = stdout.strip_suffix('\n').unwrap();
        assert_eq!(uuid::Uuid::parse_str(id).unwrap().to_string(), id);
        assert_ne!(id, STATUS_SESSION);
        assert_selected(root, id);
        let records = fork_records(root, id);
        assert_eq!(records[0]["id"], id);
        assert_ne!(records[0]["created_at"], "2026-01-01T00:00:00Z");
        assert_eq!(records.len(), 1 + 2 * (last - first + 1));
        for (i, (prompt, response)) in FORK_TURNS[first - 1..last].iter().enumerate() {
            assert_eq!(records[1 + 2 * i]["prompt"], *prompt);
            assert_eq!(records[2 + 2 * i]["response"], *response);
        }
    }
    assert_eq!(std::fs::read_to_string(log).unwrap(), original);
}

#[test]
fn fork_explicit_source_works_without_integration_and_overrides_selection() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (log, original) = seed_status_session(root, FORK_TURNS);
    let output = lm(root, root)
        .args(["fork", "--session", STATUS_SESSION, "2"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let source = stdout.trim();
    assert_ne!(source, STATUS_SESSION);
    assert_eq!(fork_records(root, source).len(), 5);

    select(root, STATUS_SESSION);
    let output = integrated_lm(root, root)
        .args(["fork", "--session", source, "--from", "2"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let id = stdout.trim();
    assert_selected(root, id);
    let records = fork_records(root, id);
    assert_eq!(records.len(), 3);
    assert_eq!(records[1]["prompt"], "two");
    assert_eq!(std::fs::read_to_string(log).unwrap(), original);
}

#[test]
fn fork_rejects_missing_empty_and_invalid_ranges_without_creating_sessions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let reject = |args: &str| {
        let output = integrated_lm(root, root)
            .args(args.split_whitespace())
            .output()
            .unwrap();
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{args}: {output:?}"
        );
    };
    reject("fork");
    seed_status_session(root, &[]);
    reject("fork");
    select(root, STATUS_SESSION);
    reject("fork");
    seed_status_session(root, FORK_TURNS);
    for args in [
        "fork 0",
        "fork -5",
        "fork 6",
        "fork --from 0",
        "fork --from -6",
        "fork 2 --from 3",
        "fork 999999999999999999999",
        "fork --session invalid",
        "fork --session 00000000-0000-4000-8000-000000000002",
    ] {
        reject(args);
    }
    assert_selected(root, STATUS_SESSION);
    assert_eq!(root.join(".lm/sessions").read_dir().unwrap().count(), 1);
}

#[test]
fn fork_checks_only_attachments_needed_by_the_new_history() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (log, _) = seed_selected_status_session(root, &FORK_TURNS[..2]);
    let mut records = fork_records(root, STATUS_SESSION);
    let hash = "1".repeat(64);
    records[1]["attachments"] = serde_json::json!([{
        "path": format!("attachments/{hash}.pdf"), "media_type": "application/pdf",
        "size": 5, "blake3": hash
    }]);
    records[4]["seq"] = 5.into();
    records.insert(
        4,
        serde_json::json!({
            "type": "compaction", "seq": 4, "invocation": 2, "at": "2026-01-01T00:00:01Z",
            "version": 1, "through": {"seq": 1, "index": 0}, "prefix_len": 1, "summary": "saved"
        }),
    );
    std::fs::write(log, jsonl(&records)).unwrap();

    let output = integrated_lm(root, root)
        .args(["fork", "1"])
        .output()
        .unwrap();
    assert!(
        !output.status.success() && output.stdout.is_empty(),
        "{output:?}"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("attachments"));
    assert_selected(root, STATUS_SESSION);
    assert_eq!(root.join(".lm/sessions").read_dir().unwrap().count(), 1);

    let output = integrated_lm(root, root).arg("fork").output().unwrap();
    assert!(output.status.success(), "{output:?}");
}
