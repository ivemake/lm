use std::{path::Path, process::Command};

fn lm(cwd: &Path, home: &Path) -> Command {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("lm"));
    command
        .current_dir(cwd)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("OPENAI_API_KEY");
    command
}

#[test]
fn global_status_needs_no_context_or_credentials() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let output = lm(temp.path(), temp.path()).output().unwrap();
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

    let status = lm(&project, temp.path()).output().unwrap();
    assert!(status.status.success());
    assert_eq!(
        String::from_utf8(status.stdout).unwrap(),
        "Session: none\nModel: codex/project-model\n"
    );

    let stored = std::fs::read_to_string(project.join(".lm/config.toml")).unwrap();
    assert_eq!(stored, "model = \"codex/project-model\"\n");
    assert!(!stored.contains("provider"));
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
fn new_without_prompt_is_a_usage_error() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let status = lm(temp.path(), temp.path()).arg("--new").status().unwrap();
    assert_eq!(status.code(), Some(2));
}

#[test]
fn readonly_flags_reach_prompt_execution() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    for flag in ["--readonly", "-ro"] {
        let output = lm(temp.path(), temp.path())
            .args([flag, "Review this code"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("no model configured")
        );

        let output = lm(temp.path(), temp.path()).arg(flag).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8(output.stderr).unwrap().contains("PROMPT"));
    }
}

#[test]
fn readonly_alias_after_separator_is_a_prompt() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let output = lm(temp.path(), temp.path())
        .args(["--", "-ro"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("no model configured")
    );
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

#[test]
fn both_forwarding_directions_reach_prompt_execution() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let output = lm(temp.path(), temp.path())
        .args(["-L", "8080:3000", "-R", "8080:5432", "hello"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("no model configured")
    );
}

fn seed_status_session(root: &Path, turns: &[(&str, &str)]) -> (std::path::PathBuf, String) {
    let id = "00000000-0000-4000-8000-000000000001";
    let dir = root.join(".lm/sessions").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(format!("sessions/{id}"), root.join(".lm/current")).unwrap();
    let mut log = serde_json::json!({
        "type": "session", "version": 1, "id": id,
        "created_at": "2026-01-01T00:00:00Z"
    })
    .to_string();
    log.push('\n');
    for (prompt, response) in turns {
        log.push_str(
            &serde_json::json!({
                "type": "turn", "started_at": "2026-01-01T00:00:00Z",
                "completed_at": "2026-01-01T00:00:01Z", "provider": "openai",
                "model": "test-model", "prompt": prompt, "response": response,
                "messages": []
            })
            .to_string(),
        );
        log.push('\n');
    }
    let path = dir.join("log.jsonl");
    std::fs::write(&path, &log).unwrap();
    (path, log)
}

#[test]
fn status_shows_numbered_history_without_credentials_or_log_changes() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let long_response = "x".repeat(150);
    let (path, original) = seed_status_session(
        temp.path(),
        &[
            ("First\n prompt", "First\tresponse"),
            ("Second prompt", &long_response),
        ],
    );
    // Repeated reads keep the same IDs and do not rewrite the legacy log.
    for _ in 0..2 {
        let output = lm(temp.path(), temp.path()).output().unwrap();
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
    let (path, original) = seed_status_session(temp.path(), &[]);
    let output = lm(temp.path(), temp.path()).output().unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Session: 00000000-0000-4000-8000-000000000001\nModel: not configured\nStarted: 2026-01-01T00:00:00Z\n"
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), original);
}
