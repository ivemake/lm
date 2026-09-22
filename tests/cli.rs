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
    for flag in ["--new", "-n"] {
        let status = lm(temp.path(), temp.path()).arg(flag).status().unwrap();
        assert_eq!(status.code(), Some(2));
    }
}

#[test]
fn write_flags_reach_prompt_execution() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    for flag in ["--write", "-w"] {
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
fn write_flag_after_separator_is_a_prompt() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let output = lm(temp.path(), temp.path())
        .args(["--", "-w"])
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

#[test]
fn history_matches_status_from_context_subdirectory() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let nested = temp.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let (path, original) = seed_status_session(
        temp.path(),
        &[
            ("First\n prompt", "First\tresponse"),
            ("Second", &"x".repeat(150)),
        ],
    );
    let current = temp.path().join(".lm/current");
    let target = std::fs::read_link(&current).unwrap();
    let status = lm(&nested, temp.path()).output().unwrap();
    assert!(status.status.success());
    for _ in 0..2 {
        let output = lm(&nested, temp.path()).arg("history").output().unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout, status.stdout);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(std::fs::read_link(&current).unwrap(), target);
    }
}

#[test]
fn full_history_prints_only_complete_user_and_final_assistant_messages() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let prompt = format!("Review:\n\n```rust\n    {}\n```", "界".repeat(150));
    let response = format!("Final answer:\n\n  {}", "z".repeat(200));
    let (path, log) = seed_status_session(temp.path(), &[(&prompt, &response), ("", "")]);
    // Keep provider history in the fixture to catch accidental raw-history rendering.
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
    assert_ne!(original, log);
    std::fs::write(&path, &original).unwrap();
    let current = temp.path().join(".lm/current");
    let target = std::fs::read_link(&current).unwrap();
    let expected = format!(
        "Session: 00000000-0000-4000-8000-000000000001\nModel: not configured\nStarted: 2026-01-01T00:00:00Z\n\n1  User:\n{prompt}\n\n   Assistant:\n{response}\n\n2  User:\n(empty)\n\n   Assistant:\n(empty)\n"
    );
    for flag in ["-f", "--full"] {
        let output = lm(temp.path(), temp.path())
            .args(["history", flag])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(std::fs::read_link(&current).unwrap(), target);
    }
    let compact = lm(temp.path(), temp.path())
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
}

#[test]
fn history_handles_absent_and_empty_sessions_like_status() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    // No context, initialized context without a session, and an empty session.
    for state in 0..3 {
        let stored = match state {
            1 => {
                let output = lm(temp.path(), temp.path()).arg("init").output().unwrap();
                assert!(output.status.success());
                None
            }
            2 => Some(seed_status_session(temp.path(), &[])),
            _ => None,
        };
        let status = lm(temp.path(), temp.path()).output().unwrap();
        assert!(status.status.success());
        for args in [
            vec!["history"],
            vec!["history", "-f"],
            vec!["history", "--full"],
        ] {
            let output = lm(temp.path(), temp.path()).args(args).output().unwrap();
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
    let (path, log) = seed_status_session(temp.path(), &turns);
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
    let current = temp.path().join(".lm/current");
    let target = std::fs::read_link(&current).unwrap();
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
            vec!["show", "1"],
            "1  User:\n(empty)\n\n   Assistant:\nred\n    text\n".into(),
        ),
    ] {
        let output = lm(&nested, temp.path()).args(args).output().unwrap();
        assert!(output.status.success(), "{:?}", output);
        assert!(output.stderr.is_empty());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(std::fs::read_link(&current).unwrap(), target);
    }
    let output = lm(&nested, temp.path())
        .args(["show", "11"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("turn 11 not found")
    );
}

#[test]
fn show_reports_absent_and_empty_sessions_without_creating_them() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    for (state, message) in [
        (0, "no lm context found"),
        (1, "no current session"),
        (2, "current session has no completed turns"),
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
            2 => Some(seed_status_session(temp.path(), &[])),
            _ => None,
        };
        for args in [vec!["show"], vec!["show", "1"]] {
            let output = lm(temp.path(), temp.path()).args(args).output().unwrap();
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
fn show_invalid_ids_are_usage_errors() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    for id in ["0", "-1", "abc", "999999999999999999999999999999"] {
        let output = lm(temp.path(), temp.path())
            .args(["show", id])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
}
